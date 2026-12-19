use crate::config::{BridgeConfig, MizanConfig, SubprocessKind, SubprocessSpec};
use crate::digest::{DigestPinStore, McpToolDescriptor, PinVerdict};
use crate::error::BridgeError;
use crate::mcp::McpStdioClient;
use crate::mizan::{MizanClient, MizanError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ManagedServerStatus {
    Stopped,
    Disabled,
    Running { tool_count: usize, digest: String },
    Unavailable { reason: String },
    Tampered { expected: String, actual: String },
    Failed { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeEntry {
    pub id: String,
    pub kind: SubprocessKind,
    pub status: ManagedServerStatus,
    pub pin_verdict: Option<PinVerdict>,
}

pub struct SubprocessSupervisor {
    specs: BTreeMap<String, SubprocessSpec>,
    clients: BTreeMap<String, McpStdioClient>,
    statuses: BTreeMap<String, ManagedServerStatus>,
    mizan_config: MizanConfig,
}

impl SubprocessSupervisor {
    pub fn from_config(config: &BridgeConfig) -> Self {
        let mut specs = BTreeMap::new();
        let mut statuses = BTreeMap::new();
        for spec in &config.subprocesses {
            let mut spec = spec.clone();
            if spec.kind == SubprocessKind::MizanAgent {
                spec.enabled = config.mizan.enabled;
            }
            let initial_status = if spec.enabled {
                ManagedServerStatus::Stopped
            } else {
                ManagedServerStatus::Disabled
            };
            let id = spec.id.clone();
            specs.insert(id.clone(), spec);
            statuses.insert(id, initial_status);
        }

        Self {
            specs,
            clients: BTreeMap::new(),
            statuses,
            mizan_config: config.mizan.clone(),
        }
    }

    pub fn register(&mut self, spec: SubprocessSpec) {
        let initial_status = if spec.enabled {
            ManagedServerStatus::Stopped
        } else {
            ManagedServerStatus::Disabled
        };
        self.statuses.insert(spec.id.clone(), initial_status);
        self.specs.insert(spec.id.clone(), spec);
    }

    pub fn statuses(&self) -> &BTreeMap<String, ManagedServerStatus> {
        &self.statuses
    }

    pub async fn probe_all(
        &mut self,
        pin_store: &mut DigestPinStore,
    ) -> Result<Vec<ProbeEntry>, BridgeError> {
        let server_ids: Vec<String> = self.specs.keys().cloned().collect();
        let mut report = Vec::with_capacity(server_ids.len());

        for server_id in server_ids {
            let entry = self.probe_one(&server_id, pin_store).await?;
            report.push(entry);
        }
        Ok(report)
    }

    pub async fn probe_one(
        &mut self,
        server_id: &str,
        pin_store: &mut DigestPinStore,
    ) -> Result<ProbeEntry, BridgeError> {
        let spec = self
            .specs
            .get(server_id)
            .cloned()
            .ok_or_else(|| BridgeError::UnknownServer(server_id.to_string()))?;

        if !spec.enabled {
            let status = ManagedServerStatus::Disabled;
            self.statuses.insert(server_id.to_string(), status.clone());
            return Ok(ProbeEntry {
                id: spec.id,
                kind: spec.kind,
                status,
                pin_verdict: None,
            });
        }

        if spec.kind == SubprocessKind::MizanAgent {
            let status = if !self.mizan_config.enabled {
                ManagedServerStatus::Disabled
            } else {
                match MizanClient::probe_health_for_config(&self.mizan_config, None).await {
                    Ok(health) => ManagedServerStatus::Running {
                        tool_count: health.modes.len(),
                        digest: format!("mizan-http:{}", health.version.unwrap_or(health.status)),
                    },
                    Err(MizanError::Unreachable { detail, .. }) => {
                        ManagedServerStatus::Unavailable { reason: detail }
                    }
                    Err(err @ MizanError::Timeout { .. }) => ManagedServerStatus::Unavailable {
                        reason: err.to_string(),
                    },
                    Err(other) => ManagedServerStatus::Failed {
                        error: other.to_string(),
                    },
                }
            };
            self.statuses.insert(server_id.to_string(), status.clone());
            return Ok(ProbeEntry {
                id: spec.id,
                kind: spec.kind,
                status,
                pin_verdict: None,
            });
        }

        if let Some(existing) = self.clients.remove(server_id) {
            if let Err(error) = existing.shutdown().await {
                tracing::debug!(server_id, %error, "failed cleanly shutting down previous MCP client");
            }
        }

        match McpStdioClient::spawn_and_initialize(&spec).await {
            Ok(mut client) => match client.list_tools_verified(pin_store).await {
                Ok((tools, verdict)) => {
                    let digest = match &verdict {
                        PinVerdict::PinnedNew { sha256, .. }
                        | PinVerdict::Matched { sha256, .. } => sha256.clone(),
                        PinVerdict::Tampered { actual, .. } => actual.clone(),
                    };
                    let status = ManagedServerStatus::Running {
                        tool_count: tools.len(),
                        digest,
                    };
                    self.clients.insert(server_id.to_string(), client);
                    self.statuses.insert(server_id.to_string(), status.clone());
                    Ok(ProbeEntry {
                        id: spec.id,
                        kind: spec.kind,
                        status,
                        pin_verdict: Some(verdict),
                    })
                }
                Err(BridgeError::ToolTamperingDetected {
                    expected, actual, ..
                }) => {
                    if let Err(error) = client.shutdown().await {
                        tracing::debug!(server_id, %error, "failed shutting down tampered MCP client");
                    }
                    let status = ManagedServerStatus::Tampered {
                        expected: expected.clone(),
                        actual: actual.clone(),
                    };
                    self.statuses.insert(server_id.to_string(), status.clone());
                    Ok(ProbeEntry {
                        id: spec.id,
                        kind: spec.kind,
                        status,
                        pin_verdict: Some(PinVerdict::Tampered { expected, actual }),
                    })
                }
                Err(error) => {
                    if let Err(shutdown_error) = client.shutdown().await {
                        tracing::debug!(server_id, %shutdown_error, "failed shutting down errored MCP client");
                    }
                    let status = ManagedServerStatus::Failed {
                        error: error.to_string(),
                    };
                    self.statuses.insert(server_id.to_string(), status.clone());
                    Ok(ProbeEntry {
                        id: spec.id,
                        kind: spec.kind,
                        status,
                        pin_verdict: None,
                    })
                }
            },
            Err(BridgeError::ServerUnavailable { reason, .. }) => {
                let status = ManagedServerStatus::Unavailable { reason };
                self.statuses.insert(server_id.to_string(), status.clone());
                Ok(ProbeEntry {
                    id: spec.id,
                    kind: spec.kind,
                    status,
                    pin_verdict: None,
                })
            }
            Err(error) => {
                let status = ManagedServerStatus::Failed {
                    error: error.to_string(),
                };
                self.statuses.insert(server_id.to_string(), status.clone());
                Ok(ProbeEntry {
                    id: spec.id,
                    kind: spec.kind,
                    status,
                    pin_verdict: None,
                })
            }
        }
    }

    pub async fn call_tool(
        &mut self,
        server_id: &str,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, BridgeError> {
        let client =
            self.clients
                .get_mut(server_id)
                .ok_or_else(|| BridgeError::ServerUnavailable {
                    server_id: server_id.to_string(),
                    reason: "server is not running or failed verification".to_string(),
                })?;
        client.call_tool(tool_name, arguments).await
    }

    pub async fn list_tools_for(
        &mut self,
        server_id: &str,
    ) -> Result<Vec<McpToolDescriptor>, BridgeError> {
        let client =
            self.clients
                .get_mut(server_id)
                .ok_or_else(|| BridgeError::ServerUnavailable {
                    server_id: server_id.to_string(),
                    reason: "server is not running".to_string(),
                })?;
        client.list_tools().await
    }

    pub async fn stop_all(&mut self) {
        let clients = std::mem::take(&mut self.clients);
        for (server_id, client) in clients {
            if let Err(error) = client.shutdown().await {
                tracing::debug!(server_id, %error, "failed shutting down managed client");
            }
            if let Some(spec) = self.specs.get(&server_id) {
                let status = if spec.enabled {
                    ManagedServerStatus::Stopped
                } else {
                    ManagedServerStatus::Disabled
                };
                self.statuses.insert(server_id, status);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn mizan_supervisor_probe_zero_network_when_disabled_and_http_health_when_enabled() {
        let temp_dir = TempDir::new().expect("temp dir");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock health server");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let body =
                r#"{"status":"ok","version":"3.1.2","modes":["auto","auto_edits","ask","plan"]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.expect("write");
            socket.shutdown().await.expect("shutdown");
        });

        // 1. Disabled by default: 0 network hits even if server_url is set.
        let mut disabled_cfg = BridgeConfig::default_for_repo(temp_dir.path());
        disabled_cfg.mizan.enabled = false;
        disabled_cfg.mizan.server_url = Some(format!("http://{addr}"));
        let mut supervisor = SubprocessSupervisor::from_config(&disabled_cfg);
        let mut pin_store = DigestPinStore::load(&disabled_cfg.pin_store_path).expect("pins");
        let entry = supervisor
            .probe_one("mizan", &mut pin_store)
            .await
            .expect("probe disabled");
        assert_eq!(entry.status, ManagedServerStatus::Disabled);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. Enabled: probes HTTP /health and transitions to Running.
        let mut enabled_cfg = BridgeConfig::default_for_repo(temp_dir.path());
        enabled_cfg.mizan.enabled = true;
        enabled_cfg.mizan.server_url = Some(format!("http://{addr}"));
        let mut enabled_sup = SubprocessSupervisor::from_config(&enabled_cfg);
        let ok_entry = enabled_sup
            .probe_one("mizan", &mut pin_store)
            .await
            .expect("probe enabled");
        assert_eq!(
            ok_entry.status,
            ManagedServerStatus::Running {
                tool_count: 4,
                digest: "mizan-http:3.1.2".to_string(),
            }
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server_task.await.expect("health task finishes");

        // 3. Enabled but closed loopback port: returns Unavailable.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral");
        let closed_addr = closed_listener.local_addr().expect("addr");
        drop(closed_listener);

        enabled_cfg.mizan.server_url = Some(format!("http://{closed_addr}"));
        enabled_cfg.mizan.health_timeout_ms = 500;
        let mut unreachable_sup = SubprocessSupervisor::from_config(&enabled_cfg);
        let unreachable_entry = unreachable_sup
            .probe_one("mizan", &mut pin_store)
            .await
            .expect("probe unreachable");
        assert!(
            matches!(
                unreachable_entry.status,
                ManagedServerStatus::Unavailable { .. }
            ),
            "expected Unavailable, got {:?}",
            unreachable_entry.status
        );
    }
}
