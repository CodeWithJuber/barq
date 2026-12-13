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

    // 3. session/prompt (/sandbox-doctor and /budget-status)
    for (req_id, prompt_cmd, expected_key) in [
        (3, "/sandbox-doctor", "platform"),
        (4, "/budget-status", "per_task_limit_usd"),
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
        "id": 5,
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
    assert_eq!(close_json["id"], 5);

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
