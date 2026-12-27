use crate::cockpit::{BudgetStatusSnapshot, CockpitDaemonSnapshot};
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEYCHAIN_PROMPT_TIMEOUT_MS: u64 = 60_000;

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

    async fn run_command_bytes(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        self.run_command_bytes_with_env(args, &[]).await
    }

    /// Runs the daemon via smol: its child reaper survives the app's own signal handling, where a
    /// short-lived tokio runtime's SIGCHLD driver left probes hanging until the timeout.
    async fn run_command_bytes_with_env(
        &self,
        args: &[&str],
        envs: &[(&str, String)],
    ) -> Result<Vec<u8>, String> {
        use smol::process::{Command, Stdio};

        let binary = self.binary_path.display();
        let mut command = Command::new(&self.binary_path);
        command
            .args(args)
            .envs(envs.iter().map(|(key, value)| (*key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(Duration::from_millis(self.timeout_ms), command.output())
            .await
            .map_err(|_| format!("{binary} timed out after {}ms", self.timeout_ms))?
            .map_err(|error| format!("failed to run {binary}: {error}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                format!("exit status {}: {stderr}", output.status)
            };
            return Err(format!("{binary} failed with {detail}"));
        }
        Ok(output.stdout)
    }

    async fn run_json_command(&self, args: &[&str]) -> Result<serde_json::Value, String> {
        let stdout = self.run_command_bytes(args).await?;
        serde_json::from_slice(&stdout)
            .map_err(|error| format!("failed to parse daemon JSON response: {error}"))
    }

    /// Caps and today's spend. The caps travel in the environment because that is how the daemon
    /// reads them; with `None` it reports its own defaults, as the agent's daemon would.
    pub async fn fetch_budget_status(
        &self,
        caps: Option<barq_router::BudgetCaps>,
    ) -> Result<BudgetStatusSnapshot, String> {
        let envs: Vec<(&str, String)> = caps.iter().flat_map(|caps| caps.env_pairs()).collect();
        let stdout = self
            .run_command_bytes_with_env(&["budget-status", "--json"], &envs)
            .await?;
        serde_json::from_slice(&stdout)
            .map_err(|error| format!("failed to parse budget-status JSON: {error}"))
    }

    /// `caps` travel as in `fetch_budget_status`; without them a refresh would show the default
    /// limits in place of the configured ones.
    pub async fn fetch_cockpit_snapshot(
        &self,
        repo_root: &Path,
        caps: Option<barq_router::BudgetCaps>,
    ) -> Result<CockpitDaemonSnapshot, String> {
        let repo_str = repo_root.to_string_lossy();
        let envs: Vec<(&str, String)> = caps.iter().flat_map(|caps| caps.env_pairs()).collect();
        let stdout = self
            .run_command_bytes_with_env(&["--repo", &repo_str, "cockpit-status", "--json"], &envs)
            .await?;
        serde_json::from_slice(&stdout)
            .map_err(|error| format!("failed to parse cockpit-status JSON: {error}"))
    }

    pub async fn provision_worktree(
        &self,
        repo_root: &Path,
        task_id: &str,
    ) -> Result<serde_json::Value, String> {
        let repo_str = repo_root.to_string_lossy();
        self.run_json_command(&["--repo", &repo_str, "worktree-create", task_id, "--json"])
            .await
    }

    pub async fn merge_worktree(
        &self,
        repo_root: &Path,
        task_id: &str,
    ) -> Result<serde_json::Value, String> {
        let repo_str = repo_root.to_string_lossy();
        self.run_json_command(&["--repo", &repo_str, "worktree-merge", task_id, "--json"])
            .await
    }

    pub async fn discard_worktree(
        &self,
        repo_root: &Path,
        task_id: &str,
    ) -> Result<serde_json::Value, String> {
        let repo_str = repo_root.to_string_lossy();
        self.run_json_command(&["--repo", &repo_str, "worktree-discard", task_id, "--json"])
            .await
    }

    pub async fn resolve_conflict(
        &self,
        repo_root: &Path,
        claim_key: &str,
        mode: &str,
        winning_value: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let repo_str = repo_root.to_string_lossy();
        let mut args = vec!["--repo", &repo_str, "conflict-resolve", claim_key, mode];
        if let Some(value) = winning_value {
            args.push("--value");
            args.push(value);
        }
        args.push("--json");
        self.run_json_command(&args).await
    }

    pub async fn send_steer(
        &self,
        repo_root: &Path,
        instruction: &str,
    ) -> Result<serde_json::Value, String> {
        let repo_str = repo_root.to_string_lossy();
        self.run_json_command(&["--repo", &repo_str, "steer", instruction, "--json"])
            .await
    }

    /// Reports Mizan key presence and server health for the given settings. The daemon never
    /// prints the key; it only answers whether one exists.
    pub async fn fetch_mizan_status(
        &self,
        enabled: bool,
        server_url: &str,
        mode: &str,
    ) -> Result<serde_json::Value, String> {
        let envs = [
            ("BARQ_MIZAN_ENABLED", enabled.to_string()),
            ("BARQ_MIZAN_SERVER_URL", server_url.to_string()),
            ("BARQ_MIZAN_DEFAULT_MODE", mode.to_string()),
        ];
        let stdout = self
            .waiting_for_a_person()
            .run_command_bytes_with_env(&["mizan-status", "--json"], &envs)
            .await?;
        serde_json::from_slice(&stdout)
            .map_err(|error| format!("failed to parse daemon JSON response: {error}"))
    }

    pub async fn fetch_keychain_check(&self) -> Result<serde_json::Value, String> {
        self.waiting_for_a_person()
            .run_json_command(&["keychain-check", "--json"])
            .await
    }

    /// Reading the key can put a Keychain prompt on screen. A person needs longer to answer it
    /// than a command needs to run, and giving up early reads as a broken connection.
    fn waiting_for_a_person(&self) -> Self {
        Self {
            timeout_ms: self.timeout_ms.max(KEYCHAIN_PROMPT_TIMEOUT_MS),
            ..self.clone()
        }
    }

    pub async fn rewind_checkpoint(
        &self,
        repo_root: &Path,
        thread_id: &str,
        checkpoint_id: &str,
        restore_files: bool,
    ) -> Result<serde_json::Value, String> {
        let repo_str = repo_root.to_string_lossy();
        let mode = if restore_files { "files" } else { "thread" };
        self.run_json_command(&[
            "--repo",
            &repo_str,
            "checkpoint-rewind",
            checkpoint_id,
            "--thread",
            thread_id,
            "--mode",
            mode,
            "--json",
        ])
        .await
    }
}

/// Runs a daemon future from a GPUI background thread, which has no ambient tokio runtime.
pub fn block_on_daemon<T>(
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("block_on_daemon must not be called inside a tokio runtime".to_string());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build tokio runtime: {error}"))?
        .block_on(work)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cockpit::{AgentRunState, CockpitState};
    use std::os::unix::fs::PermissionsExt as _;
    use tempfile::TempDir;

    /// These tests write a script and run it straight away. If another test forks in between, the
    /// forked child briefly holds the script's write handle and Linux refuses to run the file
    /// ("Text file busy", ETXTBSY; seen on CI). The tests take turns so no fork overlaps a write.
    static SCRIPT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A script written a moment ago can take seconds to start on a loaded macOS runner (the OS
    /// checks a new executable before its first run); two CI runs hit the 5 s default that way.
    /// These tests check what the client does with the script's output, not how fast it starts, so
    /// they get a generous limit. Only the timeout test keeps a tight one.
    fn client_for(script_path: &std::path::Path) -> BarqDaemonClient {
        let mut client = BarqDaemonClient::with_binary(script_path);
        client.timeout_ms = 60_000;
        client
    }

    #[tokio::test]
    async fn slow_daemon_times_out_and_is_killed() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("slow-daemon.sh");
        std::fs::write(&script_path, "#!/bin/sh\nsleep 5\n").expect("write script");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let mut client = BarqDaemonClient::with_binary(&script_path);
        client.timeout_ms = 200;

        let started = std::time::Instant::now();
        let error = client
            .fetch_budget_status(None)
            .await
            .expect_err("slow daemon must time out");
        assert!(error.contains("timed out after 200ms"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn failing_daemon_reports_stderr() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("failing-daemon.sh");
        std::fs::write(&script_path, "#!/bin/sh\necho boom >&2\nexit 3\n").expect("write script");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let error = client_for(&script_path)
            .fetch_mizan_status(true, "https://example.com", "ask")
            .await
            .expect_err("non-zero exit must fail");
        assert!(error.contains("boom"), "{error}");
    }

    // `set -u` makes the script fail unless the daemon was handed the configured caps in its env.
    #[tokio::test]
    async fn fetch_budget_status_passes_the_configured_caps_and_updates_only_the_meter() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("mock-budget-daemon.sh");
        let script = r#"#!/bin/sh
set -eu
if [ "$#" -ne 2 ] || [ "$1" != "budget-status" ] || [ "$2" != "--json" ]; then
  echo "unexpected args: $*" >&2
  exit 2
fi
cat <<EOF
{"task_spent_usd":0.0,"per_task_limit_usd":$BARQ_BUDGET_TASK_USD,"daily_spent_usd":0.75,"daily_limit_usd":$BARQ_BUDGET_DAILY_USD,"alert_percent":$BARQ_BUDGET_ALERT_PERCENT}
EOF
"#;
        std::fs::write(&script_path, script).expect("write mock daemon script");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod mock script");

        let caps = barq_router::BudgetCaps::new(2.5, 12.0, 60).expect("valid caps");
        let status = client_for(&script_path)
            .fetch_budget_status(Some(caps))
            .await
            .expect("fetch budget status from mock daemon");

        let mut state = CockpitState::default();
        state.pending_steers = vec!["keep me".to_string()];
        state.apply_budget_status(&status);

        assert!((state.meter.daily_spent_usd - 0.75).abs() < f64::EPSILON);
        assert!((state.meter.per_task_limit_usd - 2.5).abs() < f64::EPSILON);
        assert!((state.meter.daily_limit_usd - 12.0).abs() < f64::EPSILON);
        assert_eq!(state.meter.alert_percent, 60);
        assert_eq!(state.pending_steers, vec!["keep me".to_string()]);
    }

    #[tokio::test]
    async fn a_probe_that_may_wait_on_a_keychain_prompt_outlives_the_command_limit() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("prompting-daemon.sh");
        std::fs::write(&script_path, "#!/bin/sh\nsleep 1\necho '{}'\n").expect("write script");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let mut client = BarqDaemonClient::with_binary(&script_path);
        client.timeout_ms = 200;
        let status = client.fetch_mizan_status(true, "https://x.test", "ask");
        assert!(status.await.is_ok());
        assert!(client.fetch_keychain_check().await.is_ok());
        assert!(client.fetch_budget_status(None).await.is_err(), "no prompt");
    }

    #[tokio::test]
    async fn fetch_cockpit_snapshot_parses_daemon_json_and_hydrates_state() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("mock-barq-daemon.sh");
        let script = r#"#!/bin/sh
set -eu
if [ "$#" -lt 4 ] || [ "$1" != "--repo" ] || [ "$3" != "cockpit-status" ] || [ "$4" != "--json" ]; then
  echo "unexpected args: $*" >&2
  exit 2
fi
cat <<EOF
{
  "task_spent_usd": 0.42,
  "per_task_limit_usd": $BARQ_BUDGET_TASK_USD,
  "daily_spent_usd": 3.25,
  "daily_limit_usd": $BARQ_BUDGET_DAILY_USD,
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

        let client = client_for(&script_path);
        let caps = barq_router::BudgetCaps::new(1.5, 7.5, 80).expect("caps");
        let snapshot = client
            .fetch_cockpit_snapshot(temp_dir.path(), Some(caps))
            .await
            .expect("fetch snapshot from mock daemon");

        let mut state = CockpitState::default();
        state.apply_daemon_snapshot(snapshot);

        assert!((state.meter.task_spent_usd - 0.42).abs() < f64::EPSILON);
        assert!((state.meter.daily_spent_usd - 3.25).abs() < f64::EPSILON);
        assert_eq!(state.meter.per_task_limit_usd, 1.5, "the configured caps");
        assert_eq!(state.meter.daily_limit_usd, 7.5);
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

    #[tokio::test]
    async fn worktree_and_conflict_mutations_pass_exact_args_and_parse_json() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = TempDir::new().expect("create temp dir");
        let script_path = temp_dir.path().join("mock-barq-mutations.sh");
        let script = r#"#!/bin/sh
set -eu
repo_expected=""
case "$3" in
  worktree-merge)
    if [ "$#" -ne 5 ] || [ "$1" != "--repo" ] || [ "$4" != "wt-42" ] || [ "$5" != "--json" ]; then
      echo "unexpected merge args: $*" >&2
      exit 2
    fi
    printf '{"action":"merge","task_id":"%s","status":"merged"}\n' "$4"
    ;;
  worktree-discard)
    if [ "$#" -ne 5 ] || [ "$1" != "--repo" ] || [ "$4" != "wt-99" ] || [ "$5" != "--json" ]; then
      echo "unexpected discard args: $*" >&2
      exit 2
    fi
    printf '{"action":"discard","task_id":"%s","status":"discarded"}\n' "$4"
    ;;
  conflict-resolve)
    if [ "$#" -eq 8 ] && [ "$1" = "--repo" ] && [ "$4" = "db.port" ] && [ "$5" = "approve" ] && [ "$6" = "--value" ] && [ "$7" = "5432" ] && [ "$8" = "--json" ]; then
      printf '{"action":"resolve","claim_key":"%s","mode":"%s","value":"%s"}\n' "$4" "$5" "$7"
    elif [ "$#" -eq 6 ] && [ "$1" = "--repo" ] && [ "$4" = "db.port" ] && [ "$5" = "purge" ] && [ "$6" = "--json" ]; then
      printf '{"action":"resolve","claim_key":"%s","mode":"%s"}\n' "$4" "$5"
    else
      echo "unexpected resolve args: $*" >&2
      exit 2
    fi
    ;;
  steer)
    if [ "$#" -ne 5 ] || [ "$1" != "--repo" ] || [ "$4" != "Focus on barq_ui" ] || [ "$5" != "--json" ]; then
      echo "unexpected steer args: $*" >&2
      exit 2
    fi
    printf '{"action":"steer","instruction":"%s","status":"queued"}\n' "$4"
    ;;
  *)
    echo "unexpected command: $*" >&2
    exit 2
    ;;
esac
"#;
        std::fs::write(&script_path, script).expect("write mock daemon script");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod +x mock script");

        let client = client_for(&script_path);

        let merged = client
            .merge_worktree(temp_dir.path(), "wt-42")
            .await
            .expect("merge worktree");
        assert_eq!(merged["action"], "merge");
        assert_eq!(merged["task_id"], "wt-42");
        assert_eq!(merged["status"], "merged");

        let discarded = client
            .discard_worktree(temp_dir.path(), "wt-99")
            .await
            .expect("discard worktree");
        assert_eq!(discarded["action"], "discard");
        assert_eq!(discarded["task_id"], "wt-99");
        assert_eq!(discarded["status"], "discarded");

        let approved = client
            .resolve_conflict(temp_dir.path(), "db.port", "approve", Some("5432"))
            .await
            .expect("approve conflict");
        assert_eq!(approved["action"], "resolve");
        assert_eq!(approved["claim_key"], "db.port");
        assert_eq!(approved["mode"], "approve");
        assert_eq!(approved["value"], "5432");

        let purged = client
            .resolve_conflict(temp_dir.path(), "db.port", "purge", None)
            .await
            .expect("purge conflict");
        assert_eq!(purged["action"], "resolve");
        assert_eq!(purged["claim_key"], "db.port");
        assert_eq!(purged["mode"], "purge");

        let steered = client
            .send_steer(temp_dir.path(), "Focus on barq_ui")
            .await
            .expect("send steer");
        assert_eq!(steered["action"], "steer");
        assert_eq!(steered["instruction"], "Focus on barq_ui");
        assert_eq!(steered["status"], "queued");
    }
}
