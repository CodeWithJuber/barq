use agent_client_protocol::v1::schema as acp;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[tokio::test]
async fn barq_daemon_stdio_acp_v1_roundtrip_exits_cleanly() {
    let temp_dir = TempDir::new().expect("create temp repo");
    let repo_arg = temp_dir
        .path()
        .to_str()
        .expect("temp repo path is valid UTF-8");

    let mut child = Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .args(["--repo", repo_arg, "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn barq-daemon");

    let mut stdin = child.stdin.take().expect("daemon stdin");
    let stdout = child.stdout.take().expect("daemon stdout");
    let mut stdout_lines = BufReader::new(stdout).lines();

    // 1. initialize
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": acp::InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1),
    });
    stdin
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .expect("write initialize");
    stdin.flush().await.expect("flush initialize");

    let init_line = tokio::time::timeout(Duration::from_secs(5), stdout_lines.next_line())
        .await
        .expect("initialize timed out")
        .expect("read initialize")
        .expect("initialize line");
    let init_json: serde_json::Value =
        serde_json::from_str(&init_line).expect("parse initialize JSON");
    assert_eq!(init_json["id"], 1);
    let init_resp: acp::InitializeResponse =
        serde_json::from_value(init_json["result"].clone()).expect("valid InitializeResponse");
    assert!(init_resp.agent_capabilities.load_session);
    assert_eq!(
        init_resp.agent_info.as_ref().map(|info| info.name.as_str()),
        Some("barq-daemon")
    );

    // 2. session/new
    let new_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
    });
    stdin
        .write_all(format!("{new_req}\n").as_bytes())
        .await
        .expect("write session/new");
    stdin.flush().await.expect("flush session/new");

    let new_line = tokio::time::timeout(Duration::from_secs(5), stdout_lines.next_line())
        .await
        .expect("session/new timed out")
        .expect("read session/new")
        .expect("session/new line");
    let new_json: serde_json::Value =
        serde_json::from_str(&new_line).expect("parse session/new JSON");
    assert_eq!(new_json["id"], 2);
    let new_resp: acp::NewSessionResponse =
        serde_json::from_value(new_json["result"].clone()).expect("valid NewSessionResponse");

    // 3. session/prompt (/sandbox-doctor, /budget-status, /steer, /cockpit-status, /eval-scorecard, /lsp-apply-edits)
    let eval_cmd = "/eval-scorecard {\"tasks\":[{\"task_id\":\"t1\",\"attempts\":[true,false],\"cost_usd\":0.02}],\"outcomes\":[{\"predicted_prob\":0.8,\"observed\":true}],\"k\":2}";
    let lsp_cmd = "/lsp-apply-edits {\"source\":\"fn old_name() {}\\n\",\"edits\":[{\"range\":{\"start\":{\"line\":0,\"character\":3},\"end\":{\"line\":0,\"character\":11}},\"newText\":\"new_name\"}]}";

    for (req_id, prompt_cmd, expected_key) in [
        (3, "/sandbox-doctor", "platform"),
        (4, "/budget-status", "per_task_limit_usd"),
        (5, "/steer Focus on sandbox", "Focus on sandbox"),
        (6, "/cockpit-status", "control_state"),
        (7, eval_cmd, "pass_at_k"),
        (8, lsp_cmd, "fn new_name() {}"),
    ] {
        let prompt_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(
                new_resp.session_id.clone(),
                vec![prompt_cmd.into()],
            ),
        });
        stdin
            .write_all(format!("{prompt_req}\n").as_bytes())
            .await
            .expect("write session/prompt");
        stdin.flush().await.expect("flush session/prompt");

        let notif_line = tokio::time::timeout(Duration::from_secs(5), stdout_lines.next_line())
            .await
            .expect("notification timed out")
            .expect("read notification")
            .expect("notification line");
        let notif_json: serde_json::Value =
            serde_json::from_str(&notif_line).expect("parse notification JSON");
        assert_eq!(notif_json["method"], "session/update");
        let notif_text = notif_json["params"]["update"]["content"]["text"]
            .as_str()
            .expect("notification text payload");
        assert!(
            notif_text.contains(expected_key),
            "expected '{expected_key}' in notification for '{prompt_cmd}', got: {notif_text}"
        );

        let parsed_payload: serde_json::Value =
            serde_json::from_str(notif_text).expect("command reply is valid JSON");
        match req_id {
            5 => {
                assert_eq!(parsed_payload["queued"], true);
                assert_eq!(
                    parsed_payload["pending_steers"],
                    serde_json::json!(["Focus on sandbox"])
                );
            }
            6 => {
                for required_field in [
                    "task_spent_usd",
                    "per_task_limit_usd",
                    "daily_spent_usd",
                    "daily_limit_usd",
                    "cache_hit_ratio",
                    "thinking_tokens",
                    "worktrees",
                    "conflicts",
                    "pending_steers",
                    "sandbox_available",
                    "ledger_ok",
                    "control_state",
                ] {
                    assert!(
                        parsed_payload.get(required_field).is_some(),
                        "missing cockpit field '{required_field}' in {parsed_payload}"
                    );
                }
                assert_eq!(
                    parsed_payload["pending_steers"],
                    serde_json::json!(["Focus on sandbox"])
                );
                assert_eq!(parsed_payload["control_state"], "running");
            }
            7 => {
                assert_eq!(parsed_payload["eval"]["k"], 2);
                assert_eq!(parsed_payload["eval"]["pass_at_k"], 1.0);
                assert_eq!(parsed_payload["calibration"]["outcome_count"], 1);
            }
            8 => {
                assert_eq!(parsed_payload["updated"], "fn new_name() {}\n");
            }
            _ => {}
        }

        let resp_line = tokio::time::timeout(Duration::from_secs(5), stdout_lines.next_line())
            .await
            .expect("prompt response timed out")
            .expect("read prompt response")
            .expect("prompt response line");
        let resp_json: serde_json::Value =
            serde_json::from_str(&resp_line).expect("parse prompt response JSON");
        assert_eq!(resp_json["id"], req_id);
        let prompt_resp: acp::PromptResponse =
            serde_json::from_value(resp_json["result"].clone()).expect("valid PromptResponse");
        assert_eq!(prompt_resp.stop_reason, acp::StopReason::EndTurn);
    }

    // 4. session/close
    let close_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "session/close",
        "params": acp::CloseSessionRequest::new(new_resp.session_id),
    });
    stdin
        .write_all(format!("{close_req}\n").as_bytes())
        .await
        .expect("write session/close");
    stdin.flush().await.expect("flush session/close");

    let close_line = tokio::time::timeout(Duration::from_secs(5), stdout_lines.next_line())
        .await
        .expect("session/close timed out")
        .expect("read session/close")
        .expect("session/close line");
    let close_json: serde_json::Value =
        serde_json::from_str(&close_line).expect("parse session/close JSON");
    assert_eq!(close_json["id"], 9);

    // 5. Clean EOF on stdin -> daemon exits with code 0.
    stdin.shutdown().await.expect("shutdown stdin");
    drop(stdin);
    drop(stdout_lines);

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("daemon wait timed out")
        .expect("wait on barq-daemon");
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn barq_daemon_cli_cockpit_status_and_keychain_check_return_valid_json() {
    let temp_dir = TempDir::new().expect("create temp repo");
    let repo_arg = temp_dir
        .path()
        .to_str()
        .expect("temp repo path is valid UTF-8");

    let cockpit_output = Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .args(["--repo", repo_arg, "cockpit-status", "--json"])
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run cockpit-status");
    assert_eq!(
        cockpit_output.status.code(),
        Some(0),
        "cockpit-status stderr: {}",
        String::from_utf8_lossy(&cockpit_output.stderr)
    );
    let cockpit_json: serde_json::Value =
        serde_json::from_slice(&cockpit_output.stdout).expect("parse cockpit-status JSON");
    for field in [
        "task_spent_usd",
        "per_task_limit_usd",
        "daily_spent_usd",
        "daily_limit_usd",
        "cache_hit_ratio",
        "thinking_tokens",
        "worktrees",
        "conflicts",
        "pending_steers",
        "sandbox_available",
        "ledger_ok",
        "control_state",
    ] {
        assert!(
            cockpit_json.get(field).is_some(),
            "missing '{field}' in cockpit-status output: {cockpit_json}"
        );
    }

    let keychain_output = Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .args(["--repo", repo_arg, "keychain-check", "--json"])
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run keychain-check");
    assert_eq!(
        keychain_output.status.code(),
        Some(0),
        "keychain-check stderr: {}",
        String::from_utf8_lossy(&keychain_output.stderr)
    );
    let keychain_json: serde_json::Value =
        serde_json::from_slice(&keychain_output.stdout).expect("parse keychain-check JSON");
    for field in [
        "platform",
        "backend",
        "binary_present",
        "available",
        "read_only_probe",
    ] {
        assert!(
            keychain_json.get(field).is_some(),
            "missing '{field}' in keychain-check output: {keychain_json}"
        );
    }
    assert_eq!(keychain_json["read_only_probe"], true);
}
