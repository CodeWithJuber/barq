use crate::cockpit::CockpitDaemonSnapshot;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct BarqDaemonClient {
    pub binary_path: PathBuf,
    pub timeout_ms: u64,
}

impl BarqDaemonClient {
    pub fn discover() -> Self {
        #[cfg(windows)]
        let binary_name = "barq-daemon.exe";
        #[cfg(not(windows))]
        let binary_name = "barq-daemon";

        let binary_path = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|parent| parent.join(binary_name)))
            .filter(|candidate| candidate.is_file())
            .unwrap_or_else(|| PathBuf::from("barq-daemon"));

        Self {
            binary_path,
            timeout_ms: 5_000,
        }
    }

    pub fn with_binary(binary_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: binary_path.into(),
            timeout_ms: 5_000,
        }
    }

    async fn run_json_command(&self, repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut command = Command::new(&self.binary_path);
        command.arg("--repo").arg(repo_root).args(args);
        command.kill_on_drop(true);

        let timeout_duration = Duration::from_millis(self.timeout_ms);
        let output = tokio::time::timeout(timeout_duration, command.output())
            .await
            .map_err(|_| {
                format!(
                    "{} timed out after {}ms",
                    self.binary_path.display(),
                    self.timeout_ms
                )
            })?
            .map_err(|error| format!("failed to run {}: {error}", self.binary_path.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                format!("exit status {}: {stderr}", output.status)
            };
            return Err(format!(
                "{} failed with {detail}",
                self.binary_path.display()
            ));
        }

        Ok(output.stdout)
    }

    pub async fn fetch_cockpit_snapshot(
        &self,
        repo_root: &Path,
    ) -> Result<CockpitDaemonSnapshot, String> {
        let stdout = self
            .run_json_command(repo_root, &["cockpit-status", "--json"])
            .await?;
        serde_json::from_slice(&stdout)
            .map_err(|error| format!("failed to parse cockpit-status JSON: {error}"))
    }

    pub async fn provision_worktree(
        &self,
        repo_root: &Path,
        task_id: &str,
    ) -> Result<serde_json::Value, String> {
        let stdout = self
            .run_json_command(repo_root, &["worktree-create", task_id, "--json"])
            .await?;
        serde_json::from_slice(&stdout)
            .map_err(|error| format!("failed to parse worktree-create JSON: {error}"))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cockpit::{AgentRunState, CockpitState};
    use std::os::unix::fs::PermissionsExt as _;
    use tempfile::TempDir;

    #[tokio::test]
    async fn fetch_cockpit_snapshot_parses_daemon_json_and_hydrates_state() {
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("mock-barq-daemon.sh");
        let script = r#"#!/bin/sh
set -eu
if [ "$#" -lt 4 ] || [ "$1" != "--repo" ] || [ "$3" != "cockpit-status" ] || [ "$4" != "--json" ]; then
  echo "unexpected args: $*" >&2
  exit 2
fi
cat <<'EOF'
{
  "task_spent_usd": 0.42,
  "per_task_limit_usd": 5.0,
  "daily_spent_usd": 3.25,
  "daily_limit_usd": 25.0,
  "cache_hit_ratio": 0.85,
  "thinking_tokens": 2048,
  "worktrees": [
    {
      "task_id": "wt-42",
      "branch_name": "agent/wt-42",
      "port": 41042,
      "verify_verdict": "PASS",
      "lean_warning": false,
      "changed_files": ["crates/barq_ui/src/daemon_client.rs"],
      "action_state": "pending"
    }
  ],
  "conflicts": [],
  "pending_steers": ["Verify daemon client"],
  "control_state": "running"
}
EOF
"#;
        std::fs::write(&script_path, script).expect("write mock daemon script");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod +x mock script");

        let client = BarqDaemonClient::with_binary(&script_path);
        let snapshot = client
            .fetch_cockpit_snapshot(temp_dir.path())
            .await
            .expect("fetch snapshot from mock daemon");

        let mut state = CockpitState::default();
        state.apply_daemon_snapshot(snapshot);

        assert!((state.meter.task_spent_usd - 0.42).abs() < f64::EPSILON);
        assert!((state.meter.daily_spent_usd - 3.25).abs() < f64::EPSILON);
        assert!((state.meter.cache_hit_ratio - 0.85).abs() < f64::EPSILON);
        assert_eq!(state.meter.thinking_tokens, 2048);
        assert_eq!(state.worktrees.len(), 1);
        assert_eq!(state.worktrees[0].task_id, "wt-42");
        assert_eq!(
            state.pending_steers,
            vec!["Verify daemon client".to_string()]
        );
        assert_eq!(state.control.state, AgentRunState::Running);
    }
}
