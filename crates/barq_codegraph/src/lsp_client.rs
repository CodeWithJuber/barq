use crate::error::CodeGraphError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const DRAIN_INITIAL_TIMEOUT_MS: u64 = 50;
const DRAIN_FOLLOWUP_TIMEOUT_MS: u64 = 10;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspLocation {
    pub uri: String,
    pub range: LspRange,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspTextEdit {
    pub range: LspRange,
    #[serde(rename = "newText", alias = "new_text")]
    pub new_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspTextDocumentEdit {
    #[serde(rename = "textDocument")]
    pub text_document: LspVersionedTextDocumentIdentifier,
    pub edits: Vec<LspTextEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspVersionedTextDocumentIdentifier {
    pub uri: String,
    #[serde(default)]
    pub version: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspWorkspaceEdit {
    #[serde(default)]
    pub changes: BTreeMap<String, Vec<LspTextEdit>>,
    #[serde(default, rename = "documentChanges")]
    pub document_changes: Vec<LspTextDocumentEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspPublishedDiagnostic {
    pub range: LspRange,
    #[serde(default)]
    pub severity: Option<u32>,
    #[serde(default)]
    pub code: Option<serde_json::Value>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublishedDiagnostics {
    pub uri: String,
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub diagnostics: Vec<LspPublishedDiagnostic>,
}

pub struct LspStdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root_uri: String,
    next_id: u64,
    diagnostics: Vec<PublishedDiagnostics>,
}

impl LspStdioClient {
    pub async fn spawn(
        program: &str,
        args: &[&str],
        root_uri: &str,
    ) -> Result<Self, CodeGraphError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = command.spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| {
            CodeGraphError::LspProtocol("failed to capture LSP server stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            CodeGraphError::LspProtocol("failed to capture LSP server stdout".to_string())
        })?;

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            root_uri: root_uri.to_string(),
            next_id: 1,
            diagnostics: Vec::new(),
        })
    }

    pub async fn initialize(&mut self) -> Result<serde_json::Value, CodeGraphError> {
        let params = serde_json::json!({
            "processId": std::process::id(),
            "rootUri": self.root_uri,
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {},
                    "references": {},
                    "rename": { "prepareSupport": false }
                }
            }
        });
        let result = self.request("initialize", params).await?;
        self.notify("initialized", serde_json::json!({})).await?;
        Ok(result)
    }

    pub async fn did_open(
        &mut self,
        uri: &str,
        language_id: &str,
        text: &str,
    ) -> Result<(), CodeGraphError> {
        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": language_id,
                "version": 1,
                "text": text,
            }
        });
        self.notify("textDocument/didOpen", params).await
    }

    pub async fn references(
        &mut self,
        uri: &str,
        line: u32,
        character: u32,
    ) -> Result<Vec<LspLocation>, CodeGraphError> {
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "context": { "includeDeclaration": true }
        });
        let result = self.request("textDocument/references", params).await?;
        if result.is_null() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_value(result)?)
    }

    pub async fn rename(
        &mut self,
        uri: &str,
        line: u32,
        character: u32,
        new_name: &str,
    ) -> Result<LspWorkspaceEdit, CodeGraphError> {
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "newName": new_name
        });
        let result = self.request("textDocument/rename", params).await?;
        if result.is_null() {
            return Ok(LspWorkspaceEdit::default());
        }
        Ok(serde_json::from_value(result)?)
    }

    pub async fn drain_diagnostics(&mut self) -> Result<Vec<PublishedDiagnostics>, CodeGraphError> {
        let mut timeout = Duration::from_millis(DRAIN_INITIAL_TIMEOUT_MS);
        loop {
            match tokio::time::timeout(timeout, self.stdout.fill_buf()).await {
                Ok(Ok(bytes)) if !bytes.is_empty() => {
                    let message = self.read_message().await?;
                    self.handle_async_message(message).await?;
                    timeout = Duration::from_millis(DRAIN_FOLLOWUP_TIMEOUT_MS);
                }
                Ok(Ok(_)) => break,
                Ok(Err(err)) => return Err(CodeGraphError::Io(err)),
                Err(_) => break,
            }
        }
        Ok(std::mem::take(&mut self.diagnostics))
    }

    pub async fn shutdown(mut self) -> Result<(), CodeGraphError> {
        let _shutdown_res = self.request("shutdown", serde_json::Value::Null).await?;
        self.notify("exit", serde_json::Value::Null).await?;
        self.stdin.shutdown().await?;
        match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(wait_res) => {
                wait_res?;
            }
            Err(_) => {
                self.child.kill().await?;
                self.child.wait().await?;
            }
        }
        Ok(())
    }

    async fn notify(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), CodeGraphError> {
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_message(&payload).await
    }

    async fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CodeGraphError> {
        let request_id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params,
        });
        self.write_message(&payload).await?;

        loop {
            let message = self.read_message().await?;
            let msg_id = message.get("id").and_then(|val| val.as_u64());
            let has_method = message.get("method").is_some();

            if msg_id == Some(request_id) && !has_method {
                if let Some(err_obj) = message.get("error").filter(|val| !val.is_null()) {
                    return Err(CodeGraphError::LspProtocol(format!(
                        "LSP request '{method}' failed: {err_obj}"
                    )));
                }
                return Ok(message
                    .get("result")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null));
            }

            self.handle_async_message(message).await?;
        }
    }

    async fn handle_async_message(
        &mut self,
        message: serde_json::Value,
    ) -> Result<(), CodeGraphError> {
        let Some(method) = message.get("method").and_then(|val| val.as_str()) else {
            return Ok(());
        };

        if let Some(server_req_id) = message.get("id") {
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": server_req_id,
                "result": serde_json::Value::Null,
            });
            self.write_message(&response).await?;
            return Ok(());
        }

        if method == "textDocument/publishDiagnostics" {
            if let Some(params) = message.get("params") {
                let published: PublishedDiagnostics = serde_json::from_value(params.clone())?;
                self.diagnostics.push(published);
            }
        }
        Ok(())
    }

    async fn write_message(&mut self, payload: &serde_json::Value) -> Result<(), CodeGraphError> {
        let encoded = serde_json::to_vec(payload)?;
        let header = format!("Content-Length: {}\r\n\r\n", encoded.len());
        self.stdin.write_all(header.as_bytes()).await?;
        self.stdin.write_all(&encoded).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn read_message(&mut self) -> Result<serde_json::Value, CodeGraphError> {
        let mut content_length: Option<usize> = None;
        let mut line = String::new();

        loop {
            line.clear();
            let read = self.stdout.read_line(&mut line).await?;
            if read == 0 {
                return Err(CodeGraphError::LspProtocol(
                    "LSP server closed stdout before completing frame headers".to_string(),
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    let parsed = value.trim().parse::<usize>().map_err(|_| {
                        CodeGraphError::LspProtocol(format!(
                            "invalid Content-Length header '{value}'"
                        ))
                    })?;
                    content_length = Some(parsed);
                }
            }
        }

        let length = content_length.ok_or_else(|| {
            CodeGraphError::LspProtocol("LSP frame missing Content-Length header".to_string())
        })?;
        let mut body = vec![0u8; length];
        self.stdout.read_exact(&mut body).await?;
        Ok(serde_json::from_slice(&body)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOCK_LSP_PYTHON: &str = r#"
import json, sys

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        stripped = line.strip()
        if not stripped:
            break
        if b":" in stripped:
            k, v = stripped.split(b":", 1)
            if k.strip().lower() == b"content-length":
                content_length = int(v.strip())
    if content_length is None:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"referencesProvider": True, "renameProvider": True}}})
    elif method == "textDocument/didOpen":
        uri = msg["params"]["textDocument"]["uri"]
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "version": 1,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 15}},
                    "severity": 2,
                    "code": "W001",
                    "message": "mock warning on symbol"
                }]
            }
        })
    elif method == "textDocument/references":
        uri = msg["params"]["textDocument"]["uri"]
        send_msg({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {"uri": uri, "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 15}}},
                {"uri": uri, "range": {"start": {"line": 1, "character": 12}, "end": {"line": 1, "character": 20}}}
            ]
        })
    elif method == "textDocument/rename":
        uri = msg["params"]["textDocument"]["uri"]
        new_name = msg["params"]["newName"]
        send_msg({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "changes": {
                    uri: [
                        {"range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 15}}, "newText": new_name},
                        {"range": {"start": {"line": 1, "character": 12}, "end": {"line": 1, "character": 20}}, "newText": new_name}
                    ]
                }
            }
        })
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;

    #[tokio::test]
    async fn lsp_stdio_client_lifecycle_and_diagnostics_roundtrip() {
        #[cfg(windows)]
        const PYTHON_BIN: &str = "python";
        #[cfg(not(windows))]
        const PYTHON_BIN: &str = "python3";

        let root_uri = "file:///tmp/barq-lsp-test";
        let file_uri = "file:///tmp/barq-lsp-test/src/lib.rs";
        let mut client =
            LspStdioClient::spawn(PYTHON_BIN, &["-u", "-c", MOCK_LSP_PYTHON], root_uri)
                .await
                .expect("spawn mock lsp");

        let init_caps = client.initialize().await.expect("initialize succeeds");
        assert!(init_caps["capabilities"]["renameProvider"] == true);

        client
            .did_open(
                file_uri,
                "rust",
                "pub fn old_name() -> i32 { 1 }\npub fn use_it() -> i32 { old_name() }\n",
            )
            .await
            .expect("did_open succeeds");

        let diags = client
            .drain_diagnostics()
            .await
            .expect("drain diagnostics succeeds");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].uri, file_uri);
        assert_eq!(diags[0].diagnostics[0].message, "mock warning on symbol");

        let refs = client
            .references(file_uri, 0, 7)
            .await
            .expect("references succeed");
        assert_eq!(refs.len(), 2);
        assert_eq!(
            refs[1].range.start,
            LspPosition {
                line: 1,
                character: 12
            }
        );

        let rename_edit = client
            .rename(file_uri, 0, 7, "new_name")
            .await
            .expect("rename succeeds");
        let file_edits = rename_edit.changes.get(file_uri).expect("edits for uri");
        assert_eq!(file_edits.len(), 2);
        assert_eq!(file_edits[0].new_text, "new_name");

        client.shutdown().await.expect("shutdown succeeds");
    }
}
