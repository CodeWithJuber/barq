use crate::config::{MizanConfig, MizanMode};
use barq_router::{AsyncOsKeychain, LocalVaultFallback, RouterError, VerifiedCredentialStore};
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt;
use std::pin::Pin;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MizanError {
    #[error("Mizan backend is disabled (set config.mizan.enabled = true to enable)")]
    Disabled,

    #[error("Mizan server URL is not configured (set config.mizan.server_url)")]
    MissingServerUrl,

    #[error("invalid Mizan server URL '{url}': {reason}")]
    InvalidServerUrl { url: String, reason: String },

    #[error(
        "Mizan API key is not configured in keychain or vault (service='{service}', account='{account}'): {detail}"
    )]
    MissingApiKey {
        service: String,
        account: String,
        detail: String,
    },

    #[error("Mizan keychain/vault error: {0}")]
    Keychain(String),

    #[error("Mizan server at '{endpoint}' is unreachable: {detail}")]
    Unreachable { endpoint: String, detail: String },

    #[error("Mizan request to '{endpoint}' timed out after {timeout_ms}ms")]
    Timeout { endpoint: String, timeout_ms: u64 },

    #[error("Mizan endpoint '{endpoint}' returned HTTP {status}: {body}")]
    HttpStatus {
        endpoint: String,
        status: u16,
        body: String,
    },

    #[error("Mizan SSE stream protocol error: {detail}")]
    StreamProtocol { detail: String },

    /// An `error` event: Mizan's own words for the person.
    #[error("Mizan: {message}")]
    Reported { message: String },

    #[error("unsupported Mizan session mode '{mode}' (expected auto, auto_edits, ask, or plan)")]
    UnsupportedMode { mode: String },

    #[error("unknown Mizan model '{model}': pick one the server lists")]
    UnsupportedModel { model: String },

    #[error("Mizan prompt cancelled")]
    Cancelled,
}

impl MizanError {
    pub fn error_code_and_kind(&self) -> (i64, &'static str) {
        match self {
            Self::Disabled => (-32040, "mizan_disabled"),
            Self::MissingServerUrl => (-32041, "mizan_missing_url"),
            Self::InvalidServerUrl { .. } => (-32042, "mizan_invalid_url"),
            Self::MissingApiKey { .. } => (-32043, "mizan_missing_api_key"),
            Self::Keychain(_) => (-32044, "mizan_keychain_error"),
            Self::Unreachable { .. } => (-32045, "mizan_unreachable"),
            Self::Timeout { .. } => (-32046, "mizan_timeout"),
            Self::HttpStatus { .. } => (-32047, "mizan_http_error"),
            Self::StreamProtocol { .. } | Self::Reported { .. } => (-32048, "mizan_stream_error"),
            Self::UnsupportedMode { .. } => (-32602, "unsupported_mode"),
            Self::UnsupportedModel { .. } => (-32602, "unsupported_model"),
            Self::Cancelled => (-32800, "mizan_cancelled"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SakkReceipt {
    pub receipt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanAttestation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sakk_receipt: Option<SakkReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isnad_grade: Option<String>,
}

impl MizanAttestation {
    pub fn is_empty(&self) -> bool {
        self.sakk_receipt.is_none() && self.isnad_grade.is_none()
    }

    pub fn merge_from(&mut self, other: &Self) {
        if let Some(receipt) = &other.sakk_receipt {
            self.sakk_receipt = Some(receipt.clone());
        }
        if let Some(grade) = &other.isnad_grade {
            self.isnad_grade = Some(grade.clone());
        }
    }

    pub fn to_acp_meta(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        if self.is_empty() {
            return None;
        }
        let mut map = serde_json::Map::new();
        if let Some(receipt) = &self.sakk_receipt
            && let Ok(val) = serde_json::to_value(receipt)
        {
            map.insert("sakk_receipt".to_string(), val);
        }
        if let Some(grade) = &self.isnad_grade {
            map.insert(
                "isnad_grade".to_string(),
                serde_json::Value::String(grade.clone()),
            );
        }
        if map.is_empty() { None } else { Some(map) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanHealthStatus {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub modes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanChatStreamRequest {
    pub session_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<MizanMode>,
    /// A model the person picked for this chat; absent means the server's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    /// Tools Barq runs itself, on the project open in the app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client_tools: Vec<MizanClientTool>,
    /// Sent with the tools: Mizan then keeps its own server-side file tools out of this message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<MizanClientWorkspace>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanClientTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// Mizan runs a read-only tool without asking, in every mode.
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanClientWorkspace {
    /// The project folder's name, never its path.
    pub name: String,
}

/// One row of `GET /api/models`: a model this person may pick for a chat. A price the server
/// does not know stays `None`; it is never filled in from a local table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MizanModelChoice {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider_name: String,
    #[serde(default)]
    pub input_per_million: Option<f64>,
    #[serde(default)]
    pub output_per_million: Option<f64>,
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MizanModelChoices {
    /// Id of the model the server uses when a chat names none.
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    pub models: Vec<MizanModelChoice>,
}

impl MizanModelChoices {
    /// Per-million USD `(input, output)` of the picked model, or of the server's default when
    /// none is picked. `None` unless the server gave both prices: an unpriced model is never
    /// priced from a local table here.
    pub fn rates(&self, picked: Option<&str>) -> Option<(f64, f64)> {
        let id = picked.unwrap_or(&self.default);
        let model = self.models.iter().find(|model| model.id == id)?;
        let valid = |price: Option<f64>| price.filter(|usd| usd.is_finite() && *usd >= 0.0);
        Some((
            valid(model.input_per_million)?,
            valid(model.output_per_million)?,
        ))
    }
}

/// What a finished Mizan turn says about itself. A field the server did not send stays `None`;
/// nothing here is filled in from a local guess.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MizanTurnUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Only a finite, non-negative figure is believed: the spend ledger rejects anything else,
    /// and a bad number must fall back to the estimate rather than drop the charge.
    pub cost_usd: Option<f64>,
    /// Mizan's own word that `cost_usd` is its guess and not a bill.
    pub cost_estimated: bool,
}

impl MizanTurnUsage {
    /// Reads usage from a final frame, from its `usage` object or from the frame itself.
    fn from_frame(frame: &serde_json::Value) -> Option<Self> {
        let field = |key: &str| {
            frame
                .get("usage")
                .and_then(|usage| usage.get(key))
                .or_else(|| frame.get(key))
        };
        let usage = Self {
            input_tokens: field("input_tokens").and_then(serde_json::Value::as_u64),
            output_tokens: field("output_tokens").and_then(serde_json::Value::as_u64),
            cost_usd: field("cost_usd")
                .and_then(serde_json::Value::as_f64)
                .filter(|usd| usd.is_finite() && *usd >= 0.0),
            cost_estimated: field("cost_estimated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        };
        (usage != Self::default()).then_some(usage)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanApprovalDecision {
    pub approval_id: String,
    pub session_id: String,
    pub approved: bool,
    pub option_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_path: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MizanWorkflowStage {
    Task,
    Fahm,
    Tadbir,
    Izn,
    Guards,
    Sandbox,
    Sidq,
    Sakk,
}

impl MizanWorkflowStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Fahm => "fahm",
            Self::Tadbir => "tadbir",
            Self::Izn => "izn",
            Self::Guards => "guards",
            Self::Sandbox => "sandbox",
            Self::Sidq => "sidq",
            Self::Sakk => "sakk",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Task => "Task",
            Self::Fahm => "Fahm",
            Self::Tadbir => "Tadbir",
            Self::Izn => "Izn",
            Self::Guards => "Guards",
            Self::Sandbox => "Sandbox",
            Self::Sidq => "Sidq",
            Self::Sakk => "Sakk",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "task" => Some(Self::Task),
            "fahm" | "understand" => Some(Self::Fahm),
            "tadbir" | "plan" => Some(Self::Tadbir),
            "izn" | "approval" | "permission" => Some(Self::Izn),
            "guards" | "guard" => Some(Self::Guards),
            "sandbox" => Some(Self::Sandbox),
            "sidq" | "verify" => Some(Self::Sidq),
            "sakk" | "receipt" => Some(Self::Sakk),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanWorkflowStep {
    pub stage: MizanWorkflowStage,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MizanSseEvent {
    Chunk {
        text: String,
        attestation: MizanAttestation,
    },
    WorkflowStep(MizanWorkflowStep),
    ApprovalHeld {
        approval_id: String,
        tool_call_id: String,
        tool_name: String,
        title: String,
        arguments: Option<serde_json::Value>,
        decision_path: Option<String>,
        /// How long Mizan waits for the person's answer.
        answer_within: Duration,
        /// Mizan asks about this call every time, so "Always allow" would be a false promise.
        always_asks: bool,
        attestation: MizanAttestation,
    },
    /// Mizan's model uses one of the tools Barq declared; the run waits for the answer.
    ClientToolCall {
        call_id: String,
        name: String,
        input: serde_json::Value,
    },
    ModeChanged {
        mode: MizanMode,
    },
    Metadata {
        attestation: MizanAttestation,
    },
    Done {
        stop_reason: Option<String>,
        final_text: Option<String>,
        attestation: MizanAttestation,
        usage: Option<MizanTurnUsage>,
    },
    Error {
        message: String,
        code: Option<String>,
    },
}

/// Ids from the stream become one segment of a URL, so they may not carry `/`, `..` or `?`.
fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Mizan's documented wait for an approval, for a frame that does not say.
const APPROVAL_WAIT: Duration = Duration::from_secs(600);
/// A bound on what a frame may ask for, so a bad number cannot overflow the deadline.
const LONGEST_APPROVAL_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

pub fn validate_mizan_server_url(raw: &str) -> Result<String, MizanError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(MizanError::MissingServerUrl);
    }

    let parsed = reqwest::Url::parse(trimmed).map_err(|err| MizanError::InvalidServerUrl {
        url: raw.to_string(),
        reason: err.to_string(),
    })?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MizanError::InvalidServerUrl {
            url: parsed.host_str().unwrap_or_default().to_string(),
            reason: "credentials in the server URL are not allowed".to_string(),
        });
    }

    let host = parsed.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err(MizanError::InvalidServerUrl {
            url: raw.to_string(),
            reason: "URL host is missing".to_string(),
        });
    }

    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" => {
            if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
                Ok(trimmed.to_string())
            } else {
                Err(MizanError::InvalidServerUrl {
                    url: raw.to_string(),
                    reason: format!(
                        "plain HTTP is restricted to loopback hosts; use https:// for remote host '{host}'"
                    ),
                })
            }
        }
        other => Err(MizanError::InvalidServerUrl {
            url: raw.to_string(),
            reason: format!("unsupported URL scheme '{other}' (expected https or loopback http)"),
        }),
    }
}

pub async fn resolve_mizan_api_key(
    config: &MizanConfig,
    keychain: &AsyncOsKeychain,
    local_vault: Option<&LocalVaultFallback>,
) -> Result<String, MizanError> {
    let service = config.keychain_service.as_str();
    let account = config.keychain_account.as_str();

    if let Some(vault) = local_vault {
        let store = VerifiedCredentialStore::new(vault.clone());
        match store.read(service, account) {
            Ok(Some(secret)) if !secret.trim().is_empty() => return Ok(secret),
            Ok(_) => {}
            Err(err) => return Err(MizanError::Keychain(err.to_string())),
        }
    }

    if let Some(vault_path) = config.vault_path.as_ref()
        && vault_path.is_file()
        && let Ok(passphrase) = std::env::var("BARQ_VAULT_PASSPHRASE")
        && !passphrase.is_empty()
    {
        let store = VerifiedCredentialStore::new(LocalVaultFallback::open(vault_path, &passphrase));
        match store.read(service, account) {
            Ok(Some(secret)) if !secret.trim().is_empty() => return Ok(secret),
            Ok(_) => {}
            Err(err) => return Err(MizanError::Keychain(err.to_string())),
        }
    }

    match keychain.read(service, account).await {
        Ok(Some(secret)) if !secret.trim().is_empty() => Ok(secret),
        Ok(_) => Err(MizanError::MissingApiKey {
            service: service.to_string(),
            account: account.to_string(),
            detail: "secret missing or empty".to_string(),
        }),
        Err(RouterError::KeychainVerificationFailed { detail, .. }) => {
            Err(MizanError::MissingApiKey {
                service: service.to_string(),
                account: account.to_string(),
                detail,
            })
        }
        Err(other) => Err(MizanError::Keychain(other.to_string())),
    }
}

pub fn redact_secret_for_logs(_secret: &str) -> &'static str {
    "[REDACTED]"
}

#[derive(Clone)]
pub struct MizanClient {
    base_url: String,
    api_key: String,
    http: reqwest::Client,
    health_timeout: Duration,
    request_timeout: Duration,
}

impl fmt::Debug for MizanClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MizanClient")
            .field("base_url", &self.base_url)
            .field("api_key", &redact_secret_for_logs(&self.api_key))
            .field("health_timeout", &self.health_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl MizanClient {
    pub fn from_config(config: &MizanConfig, api_key: String) -> Result<Self, MizanError> {
        if !config.enabled {
            return Err(MizanError::Disabled);
        }
        let raw_url = config
            .server_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or(MizanError::MissingServerUrl)?;
        let base_url = validate_mizan_server_url(raw_url)?;
        if api_key.trim().is_empty() {
            return Err(MizanError::MissingApiKey {
                service: config.keychain_service.clone(),
                account: config.keychain_account.clone(),
                detail: "empty API key".to_string(),
            });
        }

        let health_timeout = Duration::from_millis(config.health_timeout_ms.max(100));
        let request_timeout = Duration::from_millis(config.request_timeout_ms.max(250));
        let http = reqwest::Client::builder()
            .connect_timeout(health_timeout)
            .redirect_policy(same_origin_redirects())
            .build()
            .map_err(|err| MizanError::Unreachable {
                endpoint: base_url.clone(),
                detail: format!("failed to construct HTTP client: {err}"),
            })?;

        Ok(Self {
            base_url,
            api_key,
            http,
            health_timeout,
            request_timeout,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub async fn probe_health_for_config(
        config: &MizanConfig,
        api_key: Option<&str>,
    ) -> Result<MizanHealthStatus, MizanError> {
        if !config.enabled {
            return Err(MizanError::Disabled);
        }
        let raw_url = config
            .server_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or(MizanError::MissingServerUrl)?;
        let base_url = validate_mizan_server_url(raw_url)?;
        let timeout = Duration::from_millis(config.health_timeout_ms.max(100));
        let http = reqwest::Client::builder()
            .connect_timeout(timeout)
            .redirect_policy(same_origin_redirects())
            .build()
            .map_err(|err| MizanError::Unreachable {
                endpoint: base_url.clone(),
                detail: format!("failed to construct HTTP client: {err}"),
            })?;

        execute_health_probe(&http, &base_url, api_key, timeout).await
    }

    pub async fn health_probe(&self) -> Result<MizanHealthStatus, MizanError> {
        execute_health_probe(
            &self.http,
            &self.base_url,
            Some(self.api_key.as_str()),
            self.health_timeout,
        )
        .await
    }

    pub async fn open_chat_stream(
        &self,
        request: &MizanChatStreamRequest,
    ) -> Result<MizanSseStream, MizanError> {
        let endpoint = format!("{}/api/chat/stream", self.base_url);
        let payload = serde_json::to_vec(request).map_err(|err| MizanError::StreamProtocol {
            detail: format!("failed to serialize chat stream request: {err}"),
        })?;

        let request_builder = apply_auth_header(
            self.http
                .post(&endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "text/event-stream"),
            &self.api_key,
        );
        let response =
            tokio::time::timeout(self.request_timeout, request_builder.body(payload).send())
                .await
                .map_err(|_| MizanError::Timeout {
                    endpoint: endpoint.clone(),
                    timeout_ms: self.request_timeout.as_millis() as u64,
                })?
                .map_err(|err| classify_reqwest_error(&endpoint, self.request_timeout, err))?;

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body(response).await;
            return Err(MizanError::HttpStatus {
                endpoint,
                status: status.as_u16(),
                body,
            });
        }

        let stream = response
            .bytes_stream()
            .map(|chunk_res| chunk_res.map(|chunk| chunk.to_vec()));
        Ok(MizanSseStream {
            endpoint,
            request_timeout: self.request_timeout,
            byte_stream: Box::pin(stream),
            parser: SseFrameParser::default(),
            buffered_events: VecDeque::new(),
            eof: false,
        })
    }

    /// `decision_path` comes from the stream and the request carries the user's key, so a full
    /// URL is followed only on the configured server.
    fn approval_endpoint(
        &self,
        approval_id: &str,
        decision_path: Option<&str>,
    ) -> Result<String, MizanError> {
        let refused = |url: &str, reason: &str| MizanError::InvalidServerUrl {
            url: url.to_string(),
            reason: reason.to_string(),
        };
        let raw = match decision_path {
            Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
                validate_mizan_server_url(url)?
            }
            Some(path) => format!("{}/{}", self.base_url, path.trim_start_matches('/')),
            None => format!("{}/api/chat/approvals/{approval_id}", self.base_url),
        };
        let parse =
            |url: &str| reqwest::Url::parse(url).map_err(|err| refused(url, &err.to_string()));
        // Compared after parsing, which resolves any `..`.
        let (url, base) = (parse(&raw)?, parse(&self.base_url)?);
        let under = |folder: &str| {
            let prefix = format!("{}/api/chat/{folder}/", base.path().trim_end_matches('/'));
            url.path().starts_with(&prefix)
        };
        if url.origin() != base.origin() || !(under("approvals") || under("held")) {
            return Err(refused(
                &raw,
                "an approval may only be answered on the configured server",
            ));
        }
        Ok(raw)
    }

    /// Tells Mizan no one will answer this approval, so the run stops waiting for it.
    pub async fn withdraw_approval(&self, approval_id: &str) -> Result<(), MizanError> {
        let endpoint = self.approval_endpoint(approval_id, None)?;
        self.send_checked(self.http.delete(&endpoint), &endpoint, self.request_timeout)
            .await?;
        Ok(())
    }

    pub async fn submit_approval(
        &self,
        decision: &MizanApprovalDecision,
    ) -> Result<(), MizanError> {
        let endpoint =
            self.approval_endpoint(&decision.approval_id, decision.decision_path.as_deref())?;

        let is_held = endpoint.contains("/held/");
        let decision_str = if !decision.approved {
            "deny"
        } else if decision.option_id == "allow_always" && !is_held {
            "always"
        } else {
            "allow"
        };
        let body = serde_json::json!({
            "decision": decision_str,
        });
        self.post_json(&endpoint, &body, self.request_timeout).await
    }

    /// Gives Mizan the result of a tool call it sent to Barq. Each call takes one answer.
    pub async fn answer_client_tool(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> Result<(), MizanError> {
        let endpoint = format!("{}/api/chat/client-tools/{call_id}", self.base_url);
        let body = serde_json::json!({"output": output, "is_error": is_error});
        self.post_json(&endpoint, &body, self.request_timeout).await
    }

    pub async fn steer_session(&self, session_id: &str, content: &str) -> Result<(), MizanError> {
        let endpoint = format!("{}/api/chat/{session_id}/steer", self.base_url);
        let body = serde_json::json!({
            "content": content,
        });
        self.post_json(&endpoint, &body, self.request_timeout).await
    }

    pub async fn stop_session(&self, session_id: &str) -> Result<(), MizanError> {
        let endpoint = format!("{}/api/chat/{session_id}/stop", self.base_url);
        let body = serde_json::json!({});
        let stop_timeout = self.health_timeout.min(self.request_timeout);
        self.post_json(&endpoint, &body, stop_timeout).await
    }

    pub async fn auth_me(&self) -> Result<serde_json::Value, MizanError> {
        let endpoint = format!("{}/api/auth/me", self.base_url);
        self.get_json(&endpoint, self.health_timeout).await
    }

    /// The models this person may pick, in one page of the server's maximum size.
    pub async fn list_models(&self) -> Result<MizanModelChoices, MizanError> {
        let endpoint = format!("{}/api/models?limit=200", self.base_url);
        let value = self.get_json(&endpoint, self.health_timeout).await?;
        serde_json::from_value(value).map_err(|err| MizanError::StreamProtocol {
            detail: format!("endpoint '{endpoint}' returned an unexpected shape: {err}"),
        })
    }

    pub async fn list_approvals(&self) -> Result<serde_json::Value, MizanError> {
        let endpoint = format!("{}/api/chat/approvals", self.base_url);
        self.get_json(&endpoint, self.health_timeout).await
    }

    /// Sends with the user's key and turns any answer but a success into an error.
    async fn send_checked(
        &self,
        request: reqwest::RequestBuilder,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, MizanError> {
        let request = apply_auth_header(request, &self.api_key);
        let response = tokio::time::timeout(timeout, request.send())
            .await
            .map_err(|_| MizanError::Timeout {
                endpoint: endpoint.to_string(),
                timeout_ms: timeout.as_millis() as u64,
            })?
            .map_err(|err| classify_reqwest_error(endpoint, timeout, err))?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        Err(MizanError::HttpStatus {
            endpoint: endpoint.to_string(),
            status: status.as_u16(),
            body: read_error_body(response).await,
        })
    }

    async fn get_json(
        &self,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<serde_json::Value, MizanError> {
        let response = self
            .send_checked(self.http.get(endpoint), endpoint, timeout)
            .await?;

        let content_type_is_html = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/html"));
        let bytes = tokio::time::timeout(timeout, response.bytes())
            .await
            .map_err(|_| MizanError::Timeout {
                endpoint: endpoint.to_string(),
                timeout_ms: timeout.as_millis() as u64,
            })?
            .map_err(|err| classify_reqwest_error(endpoint, timeout, err))?;
        if content_type_is_html {
            return Err(MizanError::StreamProtocol {
                detail: format!("endpoint '{endpoint}' returned HTML instead of JSON"),
            });
        }
        serde_json::from_slice(&bytes).map_err(|err| MizanError::StreamProtocol {
            detail: format!("endpoint '{endpoint}' returned invalid JSON: {err}"),
        })
    }

    async fn post_json(
        &self,
        endpoint: &str,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> Result<(), MizanError> {
        let payload = serde_json::to_vec(body).map_err(|err| MizanError::StreamProtocol {
            detail: format!("failed to serialize request payload: {err}"),
        })?;

        let request = self
            .http
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload);
        self.send_checked(request, endpoint, timeout).await?;
        Ok(())
    }
}

fn apply_auth_header(builder: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    if api_key.starts_with("mzn_") || api_key.starts_with("mizan_") {
        builder.header("X-API-Key", api_key)
    } else {
        builder.bearer_auth(api_key)
    }
}

async fn execute_health_probe(
    http: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<MizanHealthStatus, MizanError> {
    let primary_endpoint = format!("{base_url}/api/health");
    let (endpoint, response) = {
        let mut builder = http.get(&primary_endpoint);
        if let Some(secret) = api_key
            && !secret.trim().is_empty()
        {
            builder = apply_auth_header(builder, secret);
        }
        let resp = tokio::time::timeout(timeout, builder.send())
            .await
            .map_err(|_| MizanError::Timeout {
                endpoint: primary_endpoint.clone(),
                timeout_ms: timeout.as_millis() as u64,
            })?
            .map_err(|err| classify_reqwest_error(&primary_endpoint, timeout, err))?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            let fallback_endpoint = format!("{base_url}/health");
            let mut fallback_builder = http.get(&fallback_endpoint);
            if let Some(secret) = api_key
                && !secret.trim().is_empty()
            {
                fallback_builder = apply_auth_header(fallback_builder, secret);
            }
            let fallback_resp = tokio::time::timeout(timeout, fallback_builder.send())
                .await
                .map_err(|_| MizanError::Timeout {
                    endpoint: fallback_endpoint.clone(),
                    timeout_ms: timeout.as_millis() as u64,
                })?
                .map_err(|err| classify_reqwest_error(&fallback_endpoint, timeout, err))?;
            (fallback_endpoint, fallback_resp)
        } else {
            (primary_endpoint, resp)
        }
    };

    let status = response.status();
    if !status.is_success() {
        let err_body = read_error_body(response).await;
        return Err(MizanError::HttpStatus {
            endpoint,
            status: status.as_u16(),
            body: err_body,
        });
    }

    let content_type_is_html = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/html"));

    let bytes = tokio::time::timeout(timeout, response.bytes())
        .await
        .map_err(|_| MizanError::Timeout {
            endpoint: endpoint.clone(),
            timeout_ms: timeout.as_millis() as u64,
        })?
        .map_err(|err| classify_reqwest_error(&endpoint, timeout, err))?;

    let default_modes = || {
        MizanMode::all()
            .into_iter()
            .map(|m| m.as_str().to_string())
            .collect::<Vec<_>>()
    };

    if content_type_is_html {
        return Err(MizanError::StreamProtocol {
            detail: "health endpoint returned HTML instead of JSON".to_string(),
        });
    }

    if bytes.is_empty() {
        return Ok(MizanHealthStatus {
            status: "ok".to_string(),
            version: None,
            modes: default_modes(),
        });
    }

    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim_start();
    if trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html")
    {
        return Err(MizanError::StreamProtocol {
            detail: "health endpoint returned HTML instead of JSON".to_string(),
        });
    }

    let mut parsed: MizanHealthStatus =
        serde_json::from_slice(&bytes).map_err(|err| MizanError::StreamProtocol {
            detail: format!("health endpoint returned invalid JSON: {err}"),
        })?;
    if parsed.modes.is_empty() {
        parsed.modes = default_modes();
    }
    Ok(parsed)
}

/// `X-API-Key` is not a header reqwest drops when a redirect leaves the host, so such a redirect
/// is not followed.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let stays = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if stays && attempt.previous().len() <= 5 {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// The sentence inside a JSON error body, or the body as it came.
fn plain_error_text(body: &str) -> String {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    [
        "/message",
        "/detail",
        "/error",
        "/detail/message",
        "/error/message",
    ]
    .iter()
    .find_map(|path| parsed.pointer(path)?.as_str())
    .unwrap_or(body)
    .to_string()
}

async fn read_error_body(response: reqwest::Response) -> String {
    match response.bytes().await {
        Ok(bytes) => {
            let text = plain_error_text(String::from_utf8_lossy(&bytes).trim());
            match text.char_indices().nth(512) {
                Some((cut, _)) => format!("{}...", &text[..cut]),
                None => text,
            }
        }
        Err(_) => String::new(),
    }
}

fn classify_reqwest_error(endpoint: &str, timeout: Duration, err: reqwest::Error) -> MizanError {
    if err.is_timeout() {
        MizanError::Timeout {
            endpoint: endpoint.to_string(),
            timeout_ms: timeout.as_millis() as u64,
        }
    } else {
        MizanError::Unreachable {
            endpoint: endpoint.to_string(),
            detail: err.to_string(),
        }
    }
}

type ByteStream =
    Pin<Box<dyn futures::Stream<Item = Result<Vec<u8>, reqwest::Error>> + Send + 'static>>;

pub struct MizanSseStream {
    endpoint: String,
    request_timeout: Duration,
    byte_stream: ByteStream,
    parser: SseFrameParser,
    buffered_events: VecDeque<MizanSseEvent>,
    eof: bool,
}

impl MizanSseStream {
    pub async fn next_event(&mut self) -> Result<Option<MizanSseEvent>, MizanError> {
        loop {
            if let Some(event) = self.buffered_events.pop_front() {
                return Ok(Some(event));
            }
            if self.eof {
                return Ok(None);
            }

            let next_chunk = tokio::time::timeout(self.request_timeout, self.byte_stream.next())
                .await
                .map_err(|_| MizanError::Timeout {
                    endpoint: self.endpoint.clone(),
                    timeout_ms: self.request_timeout.as_millis() as u64,
                })?;

            match next_chunk {
                Some(Ok(bytes)) => {
                    let events = self.parser.push_bytes(&bytes)?;
                    self.buffered_events.extend(events);
                }
                Some(Err(err)) => {
                    return Err(classify_reqwest_error(
                        &self.endpoint,
                        self.request_timeout,
                        err,
                    ));
                }
                None => {
                    self.eof = true;
                    let trailing = self.parser.finish()?;
                    self.buffered_events.extend(trailing);
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct SseFrameParser {
    buffer: String,
}

impl SseFrameParser {
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<MizanSseEvent>, MizanError> {
        let text = std::str::from_utf8(bytes).map_err(|err| MizanError::StreamProtocol {
            detail: format!("non-UTF-8 SSE chunk: {err}"),
        })?;
        let normalized = text.replace("\r\n", "\n");
        self.buffer.push_str(&normalized);

        let mut events = Vec::new();
        while let Some(separator_idx) = self.buffer.find("\n\n") {
            let raw_frame = self.buffer[..separator_idx].to_string();
            self.buffer.drain(..separator_idx + 2);
            if let Some(event) = parse_sse_frame(&raw_frame)? {
                events.push(event);
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<MizanSseEvent>, MizanError> {
        let remainder = std::mem::take(&mut self.buffer);
        let trimmed = remainder.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        Ok(parse_sse_frame(trimmed)?.into_iter().collect())
    }
}

fn parse_sse_frame(raw_frame: &str) -> Result<Option<MizanSseEvent>, MizanError> {
    let mut event_name: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();

    for line in raw_frame.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            let value = rest.trim();
            if !value.is_empty() {
                event_name = Some(value.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(value);
        }
    }

    if data_lines.is_empty() {
        return Ok(None);
    }

    let data = data_lines.join("\n");
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed == "[DONE]" {
        return Ok(Some(MizanSseEvent::Done {
            stop_reason: Some("end_turn".to_string()),
            final_text: None,
            attestation: MizanAttestation::default(),
            usage: None,
        }));
    }

    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|err| MizanError::StreamProtocol {
            detail: format!("invalid JSON in SSE frame: {err}"),
        })?;

    let frame_type = event_name
        .as_deref()
        .or_else(|| value.get("type").and_then(|val| val.as_str()))
        .or_else(|| value.get("event").and_then(|val| val.as_str()))
        .unwrap_or("chunk");

    let attestation = extract_attestation(&value);

    match frame_type {
        "approval_request" | "approval_held" | "approval_required" | "tadbir_hold" => {
            let approval_id = value
                .get("approval_id")
                .or_else(|| value.get("id"))
                .and_then(|val| val.as_str())
                .map(str::trim)
                .filter(|val| is_plain_id(val))
                .ok_or_else(|| MizanError::StreamProtocol {
                    detail: "approval_held frame has no usable approval_id".to_string(),
                })?
                .to_string();
            let tool_name = value
                .get("tool_name")
                .or_else(|| value.get("tool"))
                .and_then(|val| val.as_str())
                .unwrap_or("tadbir_tool")
                .to_string();
            let tool_call_id = value
                .get("tool_call_id")
                .and_then(|val| val.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| approval_id.clone());
            let title = value
                .get("title")
                .or_else(|| value.get("reason"))
                .and_then(|val| val.as_str())
                .filter(|title| !title.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Mizan tool approval: {tool_name}"));
            let arguments = value
                .get("arguments")
                .or_else(|| value.get("input"))
                .cloned();
            let decision_path = value
                .get("decision_path")
                .and_then(|val| val.as_str())
                .map(str::to_string);
            let answer_within = value
                .get("expires_in")
                .and_then(serde_json::Value::as_u64)
                .map_or(APPROVAL_WAIT, |secs| {
                    Duration::from_secs(secs).min(LONGEST_APPROVAL_WAIT)
                });
            let always_asks = value
                .get("always_asks")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Ok(Some(MizanSseEvent::ApprovalHeld {
                approval_id,
                tool_call_id,
                tool_name,
                title,
                arguments,
                decision_path,
                answer_within,
                always_asks,
                attestation,
            }))
        }
        "chat_stream" | "stream" => {
            if let Some(text) = value
                .get("chunk")
                .or_else(|| value.get("delta"))
                .or_else(|| value.get("content"))
                .or_else(|| value.get("text"))
                .and_then(|val| val.as_str())
            {
                Ok(Some(MizanSseEvent::Chunk {
                    text: text.to_string(),
                    attestation,
                }))
            } else if !attestation.is_empty() {
                Ok(Some(MizanSseEvent::Metadata { attestation }))
            } else {
                Ok(None)
            }
        }
        "thinking" => {
            let phase = value
                .get("phase")
                .and_then(|val| val.as_str())
                .unwrap_or("comprehension");
            let stage = match phase.trim().to_ascii_lowercase().as_str() {
                "perception" | "comprehension" | "memory" => MizanWorkflowStage::Fahm,
                "reasoning" | "generation" => MizanWorkflowStage::Tadbir,
                "evaluation" | "reflection" => MizanWorkflowStage::Sidq,
                _ => MizanWorkflowStage::Fahm,
            };
            let detail = value
                .get("content")
                .or_else(|| value.get("detail"))
                .and_then(|val| val.as_str())
                .map(str::to_string);
            Ok(Some(MizanSseEvent::WorkflowStep(MizanWorkflowStep {
                stage,
                label: phase.to_string(),
                detail,
                status: "active".to_string(),
            })))
        }
        "client_tool_call" => {
            let text = |key: &str| value.get(key).and_then(|val| val.as_str());
            let call_id = text("call_id")
                .filter(|id| is_plain_id(id))
                .ok_or_else(|| MizanError::StreamProtocol {
                    detail: "client_tool_call frame has no usable call_id".to_string(),
                })?;
            Ok(Some(MizanSseEvent::ClientToolCall {
                call_id: call_id.to_string(),
                name: text("name").unwrap_or_default().to_string(),
                input: value.get("input").cloned().unwrap_or_default(),
            }))
        }
        "tool_start" | "tool_result" => {
            let tool_name = value
                .get("tool")
                .or_else(|| value.get("tool_name"))
                .or_else(|| value.get("name"))
                .and_then(|val| val.as_str())
                .unwrap_or("tool")
                .to_string();
            let status = if frame_type == "tool_start" {
                "running"
            } else {
                "completed"
            };
            Ok(Some(MizanSseEvent::WorkflowStep(MizanWorkflowStep {
                stage: MizanWorkflowStage::Tadbir,
                label: tool_name,
                detail: value
                    .get("summary")
                    .and_then(|val| val.as_str())
                    .map(str::to_string),
                status: status.to_string(),
            })))
        }
        "connected" | "status" | "typing" | "steer_applied" | "approval_resolved"
        | "chat_retract" | "checkpoint" | "workspace" | "preview" => {
            if !attestation.is_empty() {
                Ok(Some(MizanSseEvent::Metadata { attestation }))
            } else {
                Ok(None)
            }
        }
        "mode_changed" => {
            let mode_str = value
                .get("mode")
                .or_else(|| value.get("current_mode"))
                .and_then(|val| val.as_str())
                .ok_or_else(|| MizanError::StreamProtocol {
                    detail: "mode_changed frame missing mode".to_string(),
                })?;
            let mode =
                MizanMode::parse_mode_id(mode_str).ok_or_else(|| MizanError::UnsupportedMode {
                    mode: mode_str.to_string(),
                })?;
            Ok(Some(MizanSseEvent::ModeChanged { mode }))
        }
        "attestation" | "receipt" | "sakk" | "isnad" | "metadata" => {
            Ok(Some(MizanSseEvent::Metadata { attestation }))
        }
        "fahm" | "tadbir" | "sidq" | "guards" | "sandbox" | "stage" | "step" | "workflow_step" => {
            let raw_stage = value
                .get("stage")
                .and_then(|val| val.as_str())
                .unwrap_or(frame_type);
            let stage = MizanWorkflowStage::parse(raw_stage).unwrap_or(MizanWorkflowStage::Fahm);
            let label = value
                .get("label")
                .or_else(|| value.get("title"))
                .or_else(|| value.get("summary"))
                .and_then(|val| val.as_str())
                .unwrap_or_else(|| stage.display_name())
                .to_string();
            let detail = value
                .get("detail")
                .or_else(|| value.get("content"))
                .and_then(|val| val.as_str())
                .map(str::to_string);
            let status = value
                .get("status")
                .and_then(|val| val.as_str())
                .unwrap_or("active")
                .to_string();
            Ok(Some(MizanSseEvent::WorkflowStep(MizanWorkflowStep {
                stage,
                label,
                detail,
                status,
            })))
        }
        "done" | "chat_complete" => {
            let stop_reason = value
                .get("stop_reason")
                .or_else(|| value.get("finish_reason"))
                .and_then(|val| val.as_str())
                .map(str::to_string);
            let final_text = value
                .get("response")
                .or_else(|| value.get("content"))
                .and_then(|val| val.as_str())
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            // Names only, never values: this is how a live run shows which fields Mizan sends.
            tracing::debug!(
                keys = ?value.as_object().map(|frame| frame.keys().collect::<Vec<_>>()),
                usage_keys = ?value
                    .get("usage")
                    .and_then(serde_json::Value::as_object)
                    .map(|usage| usage.keys().collect::<Vec<_>>()),
                "Mizan final frame fields"
            );
            Ok(Some(MizanSseEvent::Done {
                stop_reason,
                final_text,
                attestation,
                usage: MizanTurnUsage::from_frame(&value),
            }))
        }
        "error" => {
            let message = value
                .get("message")
                .or_else(|| value.get("error"))
                .or_else(|| value.get("detail"))
                .and_then(|val| val.as_str())
                .unwrap_or("Mizan stream error")
                .to_string();
            let code = value
                .get("code")
                .or_else(|| value.get("error_code"))
                .and_then(|val| val.as_str())
                .map(str::to_string);
            Ok(Some(MizanSseEvent::Error { message, code }))
        }
        _ => {
            if let Some(text) = value
                .get("chunk")
                .or_else(|| value.get("delta"))
                .or_else(|| value.get("content"))
                .or_else(|| value.get("text"))
                .and_then(|val| val.as_str())
            {
                Ok(Some(MizanSseEvent::Chunk {
                    text: text.to_string(),
                    attestation,
                }))
            } else if !attestation.is_empty() {
                Ok(Some(MizanSseEvent::Metadata { attestation }))
            } else {
                Ok(None)
            }
        }
    }
}

fn extract_attestation(value: &serde_json::Value) -> MizanAttestation {
    let container = value
        .get("attestation")
        .or_else(|| value.get("metadata"))
        .or_else(|| value.get("cognitive"))
        .unwrap_or(value);

    let receipt_value = container
        .get("sakk_receipt")
        .or_else(|| container.get("sakkReceipt"))
        .or_else(|| value.get("sakk_receipt"))
        .or_else(|| value.get("sakkReceipt"));

    let sakk_receipt = receipt_value.and_then(parse_sakk_receipt);

    let isnad_grade = container
        .get("isnad_grade")
        .or_else(|| container.get("isnadGrade"))
        .or_else(|| value.get("isnad_grade"))
        .or_else(|| value.get("isnadGrade"))
        .and_then(|val| val.as_str())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    MizanAttestation {
        sakk_receipt,
        isnad_grade,
    }
}

fn parse_sakk_receipt(value: &serde_json::Value) -> Option<SakkReceipt> {
    if let Ok(receipt) = serde_json::from_value::<SakkReceipt>(value.clone())
        && !receipt.receipt_id.trim().is_empty()
    {
        return Some(receipt);
    }

    let receipt_id = value
        .get("receipt_id")
        .or_else(|| value.get("id"))
        .and_then(|val| val.as_str())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
        .or_else(|| {
            value
                .get("seq")
                .and_then(|val| val.as_u64())
                .map(|n| n.to_string())
        })?;

    Some(SakkReceipt {
        receipt_id,
        status: value
            .get("status")
            .or_else(|| value.get("outcome"))
            .and_then(|val| val.as_str())
            .map(str::to_string),
        sha256: value
            .get("sha256")
            .or_else(|| value.get("hash"))
            .and_then(|val| val.as_str())
            .map(str::to_string),
        verified: value.get("verified").and_then(|val| val.as_bool()),
        summary: value
            .get("summary")
            .or_else(|| value.get("display"))
            .and_then(|val| val.as_str())
            .map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_permits_https_and_loopback_http_only() {
        assert_eq!(
            validate_mizan_server_url("https://mizan.example.com/").expect("https valid"),
            "https://mizan.example.com"
        );
        assert_eq!(
            validate_mizan_server_url("http://127.0.0.1:8000/").expect("loopback valid"),
            "http://127.0.0.1:8000"
        );
        assert_eq!(
            validate_mizan_server_url("http://localhost:8000").expect("localhost valid"),
            "http://localhost:8000"
        );
        assert!(matches!(
            validate_mizan_server_url("http://mizan.example.com"),
            Err(MizanError::InvalidServerUrl { .. })
        ));
        assert!(matches!(
            validate_mizan_server_url(""),
            Err(MizanError::MissingServerUrl)
        ));
    }

    #[test]
    fn client_debug_redacts_api_key_and_rejects_disabled_or_missing_config() {
        let mut cfg = MizanConfig::default();
        assert!(cfg.enabled, "Mizan must be enabled by default");
        assert_eq!(
            cfg.server_url.as_deref(),
            Some("https://mizan.jubershaikh.com")
        );

        cfg.enabled = false;
        assert!(matches!(
            MizanClient::from_config(&cfg, "secret-token".to_string()),
            Err(MizanError::Disabled)
        ));

        cfg.enabled = true;
        cfg.server_url = None;
        assert!(matches!(
            MizanClient::from_config(&cfg, "secret-token".to_string()),
            Err(MizanError::MissingServerUrl)
        ));

        cfg.server_url = Some("http://127.0.0.1:8000".to_string());
        let client = MizanClient::from_config(&cfg, "super-secret-mizan-token".to_string())
            .expect("client constructs");
        let debug_str = format!("{client:?}");
        assert!(!debug_str.contains("super-secret-mizan-token"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn sse_parser_handles_partial_chunks_approvals_and_never_invents_attestation() {
        let mut parser = SseFrameParser::default();
        assert!(
            parser
                .push_bytes(b": keepalive\n\n")
                .expect("comment")
                .is_empty()
        );

        let first = parser
            .push_bytes(b"data: {\"delta\":\"Hel")
            .expect("partial frame");
        assert!(first.is_empty());

        let second = parser
            .push_bytes(b"lo\"}\n\nevent: approval_held\ndata: {\"approval_id\":\"apr-1\",\"tool_name\":\"tadbir_bash\"}\n\n")
            .expect("completed frames");
        assert_eq!(second.len(), 2);
        match &second[0] {
            MizanSseEvent::Chunk { text, attestation } => {
                assert_eq!(text, "Hello");
                assert!(attestation.is_empty());
                assert!(attestation.to_acp_meta().is_none());
            }
            other => panic!("expected chunk, got {other:?}"),
        }
        match &second[1] {
            MizanSseEvent::ApprovalHeld {
                approval_id,
                tool_name,
                attestation,
                ..
            } => {
                assert_eq!(approval_id, "apr-1");
                assert_eq!(tool_name, "tadbir_bash");
                assert!(attestation.is_empty());
            }
            other => panic!("expected approval_held, got {other:?}"),
        }

        let third = parser
            .push_bytes(
                b"event: attestation\ndata: {\"sakk_receipt\":{\"receipt_id\":\"sakk-77\",\"verified\":true},\"isnad_grade\":\"A+\"}\n\n",
            )
            .expect("attestation frame");
        assert_eq!(third.len(), 1);
        match &third[0] {
            MizanSseEvent::Metadata { attestation } => {
                assert_eq!(attestation.isnad_grade.as_deref(), Some("A+"));
                assert_eq!(
                    attestation
                        .sakk_receipt
                        .as_ref()
                        .map(|r| r.receipt_id.as_str()),
                    Some("sakk-77")
                );
                let meta = attestation.to_acp_meta().expect("meta present");
                assert!(meta.contains_key("sakk_receipt"));
                assert_eq!(meta.get("isnad_grade").and_then(|v| v.as_str()), Some("A+"));
            }
            other => panic!("expected metadata, got {other:?}"),
        }
    }

    #[test]
    fn chat_request_carries_a_model_override_only_when_one_was_picked() {
        let request = |model_override: Option<&str>| MizanChatStreamRequest {
            session_id: "s".to_string(),
            content: "hi".to_string(),
            permission_mode: None,
            model_override: model_override.map(str::to_string),
            client_tools: Vec::new(),
            workspace: None,
        };
        let unpicked = serde_json::to_value(request(None)).expect("serialize");
        assert!(unpicked.get("model_override").is_none(), "{unpicked}");
        let picked = serde_json::to_value(request(Some("m-1"))).expect("serialize");
        assert_eq!(picked["model_override"], "m-1");
    }

    #[test]
    fn model_choices_keep_an_unknown_price_unknown() {
        let choices: MizanModelChoices = serde_json::from_value(serde_json::json!({
            "default": "m-default", "total": 2, "limit": 200, "offset": 0,
            "models": [
                {"id": "m-default", "name": "Default One", "provider": "p", "provider_name": "Prov",
                 "input_per_million": 1.5, "output_per_million": 6.0, "context": 1, "vision": false, "default": true},
                {"id": "m-cheap", "name": "Cheap", "provider": "p", "provider_name": "Prov",
                 "input_per_million": null, "output_per_million": null, "context": 1, "vision": false, "default": false}
            ]
        }))
        .expect("parse");
        assert_eq!(choices.default, "m-default");
        assert_eq!(choices.models[0].input_per_million, Some(1.5));
        assert_eq!(choices.models[1].input_per_million, None);
        assert!(choices.models[0].default && !choices.models[1].default);
    }

    #[tokio::test]
    async fn list_models_asks_for_one_big_page_of_the_models_route() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock models");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let n = socket.read(&mut buf).await.expect("read");
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"default":"m-1","total":1,"limit":200,"offset":0,"models":[{"id":"m-1","name":"One","provider":"p","provider_name":"P","input_per_million":null,"output_per_million":null,"context":1,"vision":false,"default":true}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.shutdown().await.expect("shutdown");
            request
        });

        let mut cfg = MizanConfig::default();
        cfg.enabled = true;
        cfg.server_url = Some(format!("http://{addr}"));
        let client = MizanClient::from_config(&cfg, "mzn_test_key".to_string()).expect("client");
        let choices = client.list_models().await.expect("models");
        assert_eq!(choices.models.len(), 1);
        let request = server.await.expect("mock done");
        assert!(
            request.starts_with("GET /api/models?limit=200 "),
            "unexpected request line: {request}"
        );
    }

    #[tokio::test]
    async fn health_probe_prefers_api_health_json_and_rejects_html_spa_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock health");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            // 1. /api/health returns minimal live v3.3.0 JSON
            let (mut s1, _) = listener.accept().await.expect("accept 1");
            let mut buf = [0u8; 512];
            let n = s1.read(&mut buf).await.expect("read 1");
            let req1 = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req1.starts_with("GET /api/health "),
                "expected GET /api/health, got {req1}"
            );
            let body1 = r#"{"status":"ok"}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body1}",
                body1.len()
            );
            s1.write_all(resp1.as_bytes()).await.expect("write 1");
            s1.shutdown().await.expect("shutdown 1");

            // 2. SPA HTML fallback must fail loud
            let (mut s2, _) = listener.accept().await.expect("accept 2");
            let _ = s2.read(&mut buf).await.expect("read 2");
            let body2 = "<!DOCTYPE html><html><body>MIZAN</body></html>";
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                body2.len()
            );
            s2.write_all(resp2.as_bytes()).await.expect("write 2");
            s2.shutdown().await.expect("shutdown 2");
        });

        let mut cfg = MizanConfig::default();
        cfg.enabled = true;
        cfg.server_url = Some(format!("http://{addr}"));
        let status = MizanClient::probe_health_for_config(&cfg, None)
            .await
            .expect("json /api/health ok");
        assert_eq!(status.status, "ok");
        assert_eq!(status.modes.len(), 4);

        let html_err = MizanClient::probe_health_for_config(&cfg, None)
            .await
            .expect_err("HTML fallback must fail loud");
        assert!(
            matches!(html_err, MizanError::StreamProtocol { .. }),
            "expected StreamProtocol, got {html_err:?}"
        );

        server.await.expect("mock server done");
    }

    #[test]
    fn an_approval_frame_says_how_long_to_wait_and_never_has_a_blank_title() {
        let held = |fields: &str| {
            let frame = format!(
                "event: approval_request\ndata: {{\"approval_id\":\"a\",\"tool\":\"bash\"{fields}}}\n\n"
            );
            let events = SseFrameParser::default().push_bytes(frame.as_bytes());
            match events.expect("parse").remove(0) {
                MizanSseEvent::ApprovalHeld {
                    title,
                    answer_within,
                    always_asks,
                    ..
                } => (title, answer_within.as_secs(), always_asks),
                other => panic!("expected an approval, got {other:?}"),
            }
        };
        let title = "Mizan tool approval: bash".to_string();
        assert_eq!(held(""), (title.clone(), 600, false));
        assert_eq!(
            held(",\"reason\":\"\",\"expires_in\":45,\"always_asks\":true"),
            (title, 45, true)
        );
        assert_eq!(held(",\"expires_in\":18446744073709551615").1, 86_400);
    }

    #[test]
    fn an_approval_is_only_answered_on_the_configured_server() {
        let mut cfg = MizanConfig::default();
        cfg.enabled = true;
        cfg.server_url = Some("https://mizan.example".to_string());
        let client = MizanClient::from_config(&cfg, "mzn_test_key".to_string()).expect("client");
        let endpoint = |path| client.approval_endpoint("a1", path);
        let own = "https://mizan.example/api/chat/held/a1";
        for path in ["/api/chat/held/a1", "api/chat/held/a1", own] {
            assert_eq!(endpoint(Some(path)).expect("own server"), own);
        }
        assert_eq!(
            endpoint(None).expect("default"),
            "https://mizan.example/api/chat/approvals/a1"
        );
        for path in [
            "https://attacker.example/api/chat/held/a1",
            "https://mizan.example.attacker.example/a1",
            "https://mizan.example:8443/a1",
            "https://mizan.example@attacker.example/a1",
            "//attacker.example/a1",
            "/api/chat/held/../../auth/me",
            "/api/chat/session-1",
        ] {
            assert!(endpoint(Some(path)).is_err(), "{path}");
        }
        for id in ["a1", "0af_9-B"] {
            assert!(is_plain_id(id), "{id}");
        }
        for id in ["", "..", "../x", "a/b", "a?b", "a%2fb"] {
            assert!(!is_plain_id(id), "{id}");
        }
    }

    #[test]
    fn a_client_tool_call_carries_its_id_name_and_input() {
        let parse = |data: &str| parse_sse_frame(&format!("event: client_tool_call\ndata: {data}"));
        let call = parse(r#"{"call_id":"0af9","name":"read_file","input":{"path":"a.txt"}}"#);
        assert_eq!(
            call.expect("parse"),
            Some(MizanSseEvent::ClientToolCall {
                call_id: "0af9".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({"path": "a.txt"}),
            })
        );
        // The id goes into a URL.
        for data in [r#"{"name":"x"}"#, r#"{"call_id":"../stop","name":"x"}"#] {
            assert!(parse(data).is_err(), "{data}");
        }
    }

    #[tokio::test]
    async fn a_redirect_to_another_host_is_not_followed_with_the_key() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let other = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let own = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let elsewhere = other.local_addr().expect("addr");
        let mut cfg = MizanConfig::default();
        cfg.enabled = true;
        cfg.server_url = Some(format!("http://{}", own.local_addr().expect("addr")));
        let client = MizanClient::from_config(&cfg, "mzn_test_key".to_string()).expect("client");
        let answer = tokio::spawn(async move {
            let (mut socket, _) = own.accept().await.expect("accept");
            let mut request = [0_u8; 2048];
            let _ = socket.read(&mut request).await.expect("read");
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(reply.as_bytes()).await.expect("write");
        });
        let result = client.list_approvals().await;
        answer.await.expect("server");
        assert!(
            matches!(result, Err(MizanError::HttpStatus { status: 302, .. })),
            "{result:?}"
        );
        let visited =
            tokio::time::timeout(std::time::Duration::from_millis(100), other.accept()).await;
        assert!(visited.is_err(), "the other host must hear nothing");
    }

    #[test]
    fn an_error_body_reads_as_a_sentence() {
        for (body, text) in [
            (r#"{"detail":"Daily limit reached"}"#, "Daily limit reached"),
            (r#"{"error":{"message":"Bad key"}}"#, "Bad key"),
            (
                r#"{"detail":[{"loc":["body"]}]}"#,
                r#"{"detail":[{"loc":["body"]}]}"#,
            ),
            ("plain words", "plain words"),
            ("", ""),
        ] {
            assert_eq!(plain_error_text(body), text);
        }
    }

    #[test]
    fn sse_parser_handles_real_mizan_v3_3_0_wire_events() {
        let mut parser = SseFrameParser::default();
        let stream = concat!(
            "event: status\ndata: {\"type\":\"status\",\"phase\":\"context_preparation\",\"status\":\"running\"}\n\n",
            "event: thinking\ndata: {\"type\":\"thinking\",\"phase\":\"comprehension\",\"content\":\"Reading workspace\"}\n\n",
            "event: tool_start\ndata: {\"type\":\"tool_start\",\"tool\":\"read_file\"}\n\n",
            "event: approval_request\ndata: {\"type\":\"approval_request\",\"approval_id\":\"apr-9\",\"tool\":\"run_shell\",\"input\":{\"cmd\":\"ls\"},\"reason\":\"Needs permission\"}\n\n",
            "event: chat_stream\ndata: {\"type\":\"chat_stream\",\"chunk\":\"Salam\"}\n\n",
            "event: chat_complete\ndata: {\"type\":\"chat_complete\",\"finish_reason\":\"stop\",\"response\":\"Salam\",\"cognitive\":{\"sakk_receipt\":{\"seq\":7,\"hash\":\"abc123\",\"outcome\":\"done\",\"display\":\"Verified\"},\"isnad_grade\":\"A\"}}\n\n",
        );
        let events = parser
            .push_bytes(stream.as_bytes())
            .expect("parse v3.3.0 SSE");
        assert_eq!(events.len(), 5, "status control frame must be ignored");

        match &events[0] {
            MizanSseEvent::WorkflowStep(step) => {
                assert_eq!(step.stage, MizanWorkflowStage::Fahm);
                assert_eq!(step.label, "comprehension");
                assert_eq!(step.detail.as_deref(), Some("Reading workspace"));
            }
            other => panic!("expected thinking workflow step, got {other:?}"),
        }
        match &events[1] {
            MizanSseEvent::WorkflowStep(step) => {
                assert_eq!(step.stage, MizanWorkflowStage::Tadbir);
                assert_eq!(step.label, "read_file");
                assert_eq!(step.status, "running");
            }
            other => panic!("expected tool_start workflow step, got {other:?}"),
        }
        match &events[2] {
            MizanSseEvent::ApprovalHeld {
                approval_id,
                tool_name,
                title,
                arguments,
                ..
            } => {
                assert_eq!(approval_id, "apr-9");
                assert_eq!(tool_name, "run_shell");
                assert_eq!(title, "Needs permission");
                assert_eq!(
                    arguments.as_ref().map(|v| &v["cmd"]),
                    Some(&serde_json::json!("ls"))
                );
            }
            other => panic!("expected approval_request, got {other:?}"),
        }
        match &events[3] {
            MizanSseEvent::Chunk { text, .. } => assert_eq!(text, "Salam"),
            other => panic!("expected chat_stream chunk, got {other:?}"),
        }
        match &events[4] {
            MizanSseEvent::Done {
                stop_reason,
                final_text,
                attestation,
                ..
            } => {
                assert_eq!(stop_reason.as_deref(), Some("stop"));
                assert_eq!(final_text.as_deref(), Some("Salam"));
                assert_eq!(attestation.isnad_grade.as_deref(), Some("A"));
                let receipt = attestation.sakk_receipt.as_ref().expect("receipt");
                assert_eq!(receipt.receipt_id, "7");
                assert_eq!(receipt.sha256.as_deref(), Some("abc123"));
                assert_eq!(receipt.status.as_deref(), Some("done"));
            }
            other => panic!("expected chat_complete done, got {other:?}"),
        }
    }

    fn priced_model(id: &str, input: Option<f64>, output: Option<f64>) -> MizanModelChoice {
        MizanModelChoice {
            id: id.to_string(),
            name: id.to_string(),
            provider_name: String::new(),
            input_per_million: input,
            output_per_million: output,
            default: false,
        }
    }

    #[test]
    fn rates_come_from_the_picked_model_else_the_servers_default_and_never_from_a_guess() {
        let choices = MizanModelChoices {
            default: "d".to_string(),
            models: vec![
                priced_model("d", Some(1.5), Some(6.0)),
                priced_model("p", Some(0.1), Some(0.4)),
                priced_model("half", Some(1.0), None),
                priced_model("negative", Some(-1.0), Some(2.0)),
                priced_model("free", Some(0.0), Some(0.0)),
            ],
        };
        assert_eq!(
            choices.rates(None),
            Some((1.5, 6.0)),
            "no pick means the default"
        );
        assert_eq!(choices.rates(Some("p")), Some((0.1, 0.4)));
        assert_eq!(
            choices.rates(Some("free")),
            Some((0.0, 0.0)),
            "free is a price"
        );
        assert_eq!(
            choices.rates(Some("half")),
            None,
            "one price is not a price"
        );
        assert_eq!(choices.rates(Some("negative")), None);
        assert_eq!(
            choices.rates(Some("gone")),
            None,
            "an unlisted model is unpriced"
        );
    }

    fn done_usage(frame: &str) -> Option<MizanTurnUsage> {
        let raw = format!("event: done\ndata: {frame}\n\n");
        match parse_sse_frame(&raw).expect("parses").expect("an event") {
            MizanSseEvent::Done { usage, .. } => usage,
            other => panic!("expected done, got {other:?}"),
        }
    }

    #[test]
    fn a_done_frame_with_top_level_usage_reports_it() {
        let usage = done_usage(
            r#"{"stop_reason":"end_turn","input_tokens":120,"output_tokens":30,"cost_usd":0.0042}"#,
        )
        .expect("usage");
        assert_eq!(
            usage,
            MizanTurnUsage {
                input_tokens: Some(120),
                output_tokens: Some(30),
                cost_usd: Some(0.0042),
                cost_estimated: false,
            }
        );
    }

    #[test]
    fn a_done_frame_with_a_usage_object_reports_it() {
        let usage = done_usage(
            r#"{"finish_reason":"stop","usage":{"input_tokens":7,"output_tokens":3,"cost_usd":0.5}}"#,
        )
        .expect("usage");
        assert_eq!(usage.cost_usd, Some(0.5));
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(7), Some(3))
        );
    }

    #[test]
    fn a_cost_mizan_calls_its_own_estimate_is_kept_as_an_estimate() {
        let flag = |frame: &str| done_usage(frame).expect("usage").cost_estimated;
        assert!(flag(
            r#"{"usage":{"cost_usd":0.0003,"cost_estimated":true}}"#
        ));
        assert!(!flag(
            r#"{"usage":{"cost_usd":0.0003,"cost_estimated":false}}"#
        ));
        assert!(!flag(r#"{"usage":{"cost_usd":0.0003}}"#));
    }

    #[test]
    fn a_done_frame_that_reports_nothing_leaves_usage_absent() {
        assert_eq!(done_usage(r#"{"stop_reason":"end_turn"}"#), None);
        assert_eq!(done_usage(r#"{"usage":{}}"#), None);
        // A done sent as `[DONE]` carries nothing either.
        match parse_sse_frame("data: [DONE]\n\n")
            .expect("parses")
            .expect("event")
        {
            MizanSseEvent::Done { usage, .. } => assert_eq!(usage, None),
            other => panic!("expected done, got {other:?}"),
        }
    }

    #[test]
    fn a_cost_that_cannot_be_a_bill_is_dropped_but_the_token_counts_stay() {
        for bad in ["-0.01", "\"free\"", "null"] {
            let frame = format!(r#"{{"usage":{{"input_tokens":5,"cost_usd":{bad}}}}}"#);
            let usage = done_usage(&frame).expect("tokens still reported");
            assert_eq!(usage.cost_usd, None, "cost {bad} must not be believed");
            assert_eq!(usage.input_tokens, Some(5));
        }
    }

    #[tokio::test]
    #[ignore = "hits live https://mizan.jubershaikh.com/api/health"]
    async fn live_mizan_health_probe_jubershaikh() {
        let mut cfg = MizanConfig::default();
        cfg.enabled = true;
        cfg.server_url = Some("https://mizan.jubershaikh.com".to_string());
        cfg.health_timeout_ms = 8_000;
        let status = MizanClient::probe_health_for_config(&cfg, None)
            .await
            .expect("live https://mizan.jubershaikh.com/api/health reachable");
        println!("LIVE_MIZAN_HEALTH={status:?}");
        assert_eq!(status.status, "ok");
        assert_eq!(status.modes.len(), 4);
    }

    #[tokio::test]
    async fn auth_me_and_list_approvals_send_x_api_key_for_mzn_prefix() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock auth");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            for (expected_path, body) in [
                (
                    "GET /api/auth/me ",
                    r#"{"username":"admin","role":"admin","auth_type":"api_key"}"#,
                ),
                ("GET /api/chat/approvals ", r#"{"approvals":[]}"#),
            ] {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.expect("read");
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req.starts_with(expected_path),
                    "expected {expected_path}, got {req}"
                );
                let lower = req.to_ascii_lowercase();
                assert!(
                    lower.contains("x-api-key: mzn_test_key_001"),
                    "expected X-API-Key header in {req}"
                );
                assert!(
                    !lower.contains("authorization: bearer"),
                    "must not send Bearer header for mzn_ key in {req}"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.expect("write");
                socket.shutdown().await.expect("shutdown");
            }
        });

        let mut cfg = MizanConfig::default();
        cfg.enabled = true;
        cfg.server_url = Some(format!("http://{addr}"));
        let client =
            MizanClient::from_config(&cfg, "mzn_test_key_001".to_string()).expect("client");

        let me = client.auth_me().await.expect("auth/me ok");
        assert_eq!(me["role"], "admin");
        assert_eq!(me["auth_type"], "api_key");

        let approvals = client.list_approvals().await.expect("approvals ok");
        assert_eq!(approvals["approvals"], serde_json::json!([]));

        server.await.expect("mock server done");
    }

    #[tokio::test]
    #[ignore = "live authenticated check against https://mizan.jubershaikh.com using macOS Keychain"]
    async fn live_mizan_authenticated_end_to_end_via_keychain() {
        let mut cfg = MizanConfig::default();
        cfg.health_timeout_ms = 8_000;
        cfg.request_timeout_ms = 30_000;

        let api_key = match resolve_mizan_api_key(&cfg, &AsyncOsKeychain::new(), None).await {
            Ok(key) => key,
            Err(MizanError::MissingApiKey {
                service, account, ..
            }) => {
                panic!(
                    "BLOCKED: no Mizan API key found in macOS Keychain for service='{service}', account='{account}'. Add it locally via Keychain before rerunning."
                );
            }
            Err(err) => panic!("Keychain resolution failed: {err}"),
        };

        let client = MizanClient::from_config(&cfg, api_key).expect("construct live Mizan client");

        let health = client.health_probe().await.expect("live /api/health");
        assert_eq!(health.status, "ok");
        println!("LIVE_AUTH_HEALTH={}", health.status);

        let me = client.auth_me().await.expect("live /api/auth/me");
        assert!(me.is_object());
        println!(
            "LIVE_AUTH_ME role={:?} auth_type={:?} username={:?}",
            me.get("role"),
            me.get("auth_type"),
            me.get("username")
        );

        let approvals = client
            .list_approvals()
            .await
            .expect("live /api/chat/approvals");
        println!(
            "LIVE_APPROVALS_TYPE={}",
            if approvals.is_array() {
                "array"
            } else {
                "object"
            }
        );

        let mut stream = client
            .open_chat_stream(&MizanChatStreamRequest {
                session_id: "barq_live_plan_check".to_string(),
                content: "Reply with exactly: BARQ_OK".to_string(),
                permission_mode: Some(MizanMode::Plan),
                model_override: None,
                client_tools: Vec::new(),
                workspace: None,
            })
            .await
            .expect("live POST /api/chat/stream (plan mode)");

        let mut collected = String::new();
        let mut steps = 0usize;
        while let Some(event) = stream.next_event().await.expect("next SSE event") {
            match event {
                MizanSseEvent::Chunk { text, .. } => collected.push_str(&text),
                MizanSseEvent::WorkflowStep(_) => steps += 1,
                MizanSseEvent::Done { final_text, .. } => {
                    if collected.is_empty()
                        && let Some(text) = final_text
                    {
                        collected.push_str(&text);
                    }
                    break;
                }
                MizanSseEvent::Error { message, code } => {
                    panic!("live Mizan SSE error (code={code:?}): {message}");
                }
                _ => {}
            }
        }
        assert!(
            !collected.trim().is_empty(),
            "expected non-empty reply from live Mizan plan-mode SSE"
        );
        println!("LIVE_CHAT_PLAN_STEPS={steps} LIVE_CHAT_PLAN_REPLY={collected}");
    }
}
