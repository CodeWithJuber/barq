use crate::airgap::{InlineEditPrediction, LocalModelProvider, LocalPatchProposal};
use crate::budget::TurnUsage;
use crate::error::RouterError;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatCompletionResponse {
    pub content: String,
    pub model: String,
    pub usage: TurnUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InlineCompletionResponse {
    pub text: String,
    pub model: String,
    pub usage: TurnUsage,
}

#[derive(Debug, Clone)]
pub struct OpenAiCompatHttpClient {
    endpoint: String,
    connect_addr: String,
    host_header: String,
    base_path: String,
    timeout: Duration,
}

impl OpenAiCompatHttpClient {
    pub fn new(endpoint: impl Into<String>) -> Result<Self, RouterError> {
        Self::with_timeout(endpoint, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    pub fn with_timeout(
        endpoint: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, RouterError> {
        let raw = endpoint.into();
        let trimmed = raw.trim().trim_end_matches('/').to_string();
        let Some(without_scheme) = trimmed.strip_prefix("http://") else {
            return Err(RouterError::LocalInferenceFailed(format!(
                "unsupported endpoint scheme in '{trimmed}' (expected http://host:port)"
            )));
        };
        if without_scheme.is_empty() {
            return Err(RouterError::LocalInferenceFailed(
                "endpoint host cannot be empty".to_string(),
            ));
        }

        let (authority, raw_path) = match without_scheme.find('/') {
            Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
            None => (without_scheme, ""),
        };
        if authority.is_empty() {
            return Err(RouterError::LocalInferenceFailed(format!(
                "missing host in endpoint '{trimmed}'"
            )));
        }

        let connect_addr = parse_connect_addr(authority)?;
        let host_header = authority.to_string();
        let base_path = raw_path.trim_end_matches('/').to_string();

        Ok(Self {
            endpoint: trimmed,
            connect_addr,
            host_header,
            base_path,
            timeout,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    fn resolve_api_path(&self, suffix: &str) -> String {
        if self.base_path.is_empty() {
            format!("/v1{suffix}")
        } else if self.base_path.ends_with("/v1") {
            format!("{}{suffix}", self.base_path)
        } else {
            format!("{}/v1{suffix}", self.base_path)
        }
    }

    pub async fn chat_completion(
        &self,
        model_id: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<ChatCompletionResponse, RouterError> {
        let payload = serde_json::json!({
            "model": model_id,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ],
            "temperature": 0.0
        });
        let path = self.resolve_api_path("/chat/completions");
        let body = self.post_json(&path, &payload).await?;
        let parsed: RawChatCompletion = serde_json::from_slice(&body)?;
        let choice = parsed.choices.into_iter().next().ok_or_else(|| {
            RouterError::LocalInferenceFailed("chat completion returned empty choices".to_string())
        })?;

        Ok(ChatCompletionResponse {
            content: choice.message.content,
            model: parsed.model.unwrap_or_else(|| model_id.to_string()),
            usage: parsed.usage.into_turn_usage("chat_completion"),
        })
    }

    pub async fn inline_completion(
        &self,
        model_id: &str,
        prompt: &str,
    ) -> Result<InlineCompletionResponse, RouterError> {
        let payload = serde_json::json!({
            "model": model_id,
            "prompt": prompt,
            "max_tokens": 128,
            "temperature": 0.0
        });
        let path = self.resolve_api_path("/completions");
        let body = self.post_json(&path, &payload).await?;
        let parsed: RawInlineCompletion = serde_json::from_slice(&body)?;
        let choice = parsed.choices.into_iter().next().ok_or_else(|| {
            RouterError::LocalInferenceFailed(
                "inline completion returned empty choices".to_string(),
            )
        })?;

        Ok(InlineCompletionResponse {
            text: choice.text,
            model: parsed.model.unwrap_or_else(|| model_id.to_string()),
            usage: parsed.usage.into_turn_usage("inline_completion"),
        })
    }

    async fn post_json(
        &self,
        path: &str,
        payload: &serde_json::Value,
    ) -> Result<Vec<u8>, RouterError> {
        let json_bytes = serde_json::to_vec(payload)?;
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.host_header,
            json_bytes.len()
        );

        let connect_addr = self.connect_addr.clone();
        let timeout_duration = self.timeout;

        let future = async move {
            let mut stream = TcpStream::connect(&connect_addr).await?;
            stream.write_all(request.as_bytes()).await?;
            stream.write_all(&json_bytes).await?;
            stream.flush().await?;
            read_http_response(&mut stream).await
        };

        let response = tokio::time::timeout(timeout_duration, future)
            .await
            .map_err(|_| {
                RouterError::LocalInferenceFailed(format!(
                    "HTTP request to '{}' timed out after {}ms",
                    self.endpoint,
                    timeout_duration.as_millis()
                ))
            })??;

        if !(200..300).contains(&response.status) {
            return Err(RouterError::HttpStatus {
                status: response.status,
                body: String::from_utf8_lossy(&response.body).into_owned(),
            });
        }

        Ok(response.body)
    }
}

pub struct HttpLocalModelProvider {
    client: OpenAiCompatHttpClient,
    usages: Mutex<Vec<TurnUsage>>,
}

impl HttpLocalModelProvider {
    pub fn new(client: OpenAiCompatHttpClient) -> Self {
        Self {
            client,
            usages: Mutex::new(Vec::new()),
        }
    }

    pub fn from_endpoint(endpoint: impl Into<String>) -> Result<Self, RouterError> {
        Ok(Self::new(OpenAiCompatHttpClient::new(endpoint)?))
    }

    pub fn client(&self) -> &OpenAiCompatHttpClient {
        &self.client
    }

    pub fn last_usage(&self) -> Option<TurnUsage> {
        self.usages
            .lock()
            .ok()
            .and_then(|guard| guard.last().cloned())
    }

    pub fn recorded_usages(&self) -> Vec<TurnUsage> {
        self.usages
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn cumulative_usage(&self) -> TurnUsage {
        let usages = self.recorded_usages();
        let mut total = TurnUsage {
            stage: "local_cumulative".to_string(),
            input_tokens: 0,
            cached_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            thinking_tokens: 0,
        };
        for usage in usages {
            total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
            total.cached_read_tokens = total
                .cached_read_tokens
                .saturating_add(usage.cached_read_tokens);
            total.cache_write_tokens = total
                .cache_write_tokens
                .saturating_add(usage.cache_write_tokens);
            total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
            total.thinking_tokens = total.thinking_tokens.saturating_add(usage.thinking_tokens);
        }
        total
    }

    fn record_usage(&self, usage: TurnUsage) {
        if let Ok(mut guard) = self.usages.lock() {
            guard.push(usage);
        }
    }
}

impl LocalModelProvider for HttpLocalModelProvider {
    fn predict_inline_edit(
        &self,
        model_id: &str,
        file_path: &str,
        prefix: &str,
    ) -> Result<InlineEditPrediction, RouterError> {
        let prompt = format!("// file: {file_path}\n{prefix}");
        let response = block_on_tokio(self.client.inline_completion(model_id, &prompt))?;
        self.record_usage(response.usage);
        Ok(InlineEditPrediction {
            file_path: file_path.to_string(),
            insert_text: response.text,
            confidence: 0.9,
            model_id: response.model,
        })
    }

    fn propose_patch(
        &self,
        model_id: &str,
        file_path: &str,
        instruction: &str,
    ) -> Result<LocalPatchProposal, RouterError> {
        let system_prompt =
            "You are a local air-gapped coding assistant. Return updated file content directly.";
        let user_prompt = format!("File: {file_path}\nInstruction: {instruction}");
        let response = block_on_tokio(self.client.chat_completion(
            model_id,
            system_prompt,
            &user_prompt,
        ))?;
        self.record_usage(response.usage);
        Ok(LocalPatchProposal {
            file_path: file_path.to_string(),
            updated_content: response.content,
            model_id: response.model,
        })
    }
}

fn block_on_tokio<F, T>(future: F) -> Result<T, RouterError>
where
    F: Future<Output = Result<T, RouterError>> + Send,
    T: Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            if matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ) {
                tokio::task::block_in_place(|| handle.block_on(future))
            } else {
                std::thread::scope(|scope| {
                    let join = scope.spawn(move || -> Result<T, RouterError> {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?;
                        runtime.block_on(future)
                    });
                    match join.join() {
                        Ok(result) => result,
                        Err(_) => Err(RouterError::LocalInferenceFailed(
                            "helper runtime thread panicked during HTTP request".to_string(),
                        )),
                    }
                })
            }
        }
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(future)
        }
    }
}

fn parse_connect_addr(authority: &str) -> Result<String, RouterError> {
    if authority.starts_with('[') {
        let Some(end_bracket) = authority.find(']') else {
            return Err(RouterError::LocalInferenceFailed(format!(
                "malformed IPv6 host in '{authority}'"
            )));
        };
        let rest = &authority[end_bracket + 1..];
        if rest.is_empty() {
            return Ok(format!("{authority}:80"));
        }
        let Some(port_str) = rest.strip_prefix(':') else {
            return Err(RouterError::LocalInferenceFailed(format!(
                "invalid port suffix in '{authority}'"
            )));
        };
        port_str.parse::<u16>().map_err(|_| {
            RouterError::LocalInferenceFailed(format!("invalid port '{port_str}' in '{authority}'"))
        })?;
        return Ok(authority.to_string());
    }

    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(RouterError::LocalInferenceFailed(format!(
                "missing host in '{authority}'"
            )));
        }
        port_str.parse::<u16>().map_err(|_| {
            RouterError::LocalInferenceFailed(format!("invalid port '{port_str}' in '{authority}'"))
        })?;
        Ok(authority.to_string())
    } else {
        Ok(format!("{authority}:80"))
    }
}

struct HttpRawResponse {
    status: u16,
    body: Vec<u8>,
}

async fn read_http_response(stream: &mut TcpStream) -> Result<HttpRawResponse, RouterError> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buffer) {
            break pos;
        }
        if buffer.len() >= MAX_HEADER_BYTES {
            return Err(RouterError::LocalInferenceFailed(
                "HTTP response headers exceeded 64 KiB limit".to_string(),
            ));
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(RouterError::LocalInferenceFailed(
                "unexpected EOF while reading HTTP response headers".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let header_bytes = &buffer[..header_end];
    let remainder = buffer[header_end + 4..].to_vec();
    let header_text = String::from_utf8_lossy(header_bytes);
    let mut lines = header_text.split("\r\n");

    let status_line = lines.next().ok_or_else(|| {
        RouterError::LocalInferenceFailed("missing HTTP response status line".to_string())
    })?;
    let status = parse_status_code(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let lower_name = name.trim().to_ascii_lowercase();
            let trimmed_value = value.trim();
            if lower_name == "content-length" {
                let parsed = trimmed_value.parse::<usize>().map_err(|_| {
                    RouterError::LocalInferenceFailed(format!(
                        "invalid Content-Length header '{trimmed_value}'"
                    ))
                })?;
                content_length = Some(parsed);
            } else if lower_name == "transfer-encoding"
                && trimmed_value.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let body = if is_chunked {
        read_chunked_body(stream, remainder).await?
    } else if let Some(expected_len) = content_length {
        read_fixed_body(stream, remainder, expected_len).await?
    } else {
        read_until_eof(stream, remainder).await?
    };

    Ok(HttpRawResponse { status, body })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_status_code(status_line: &str) -> Result<u16, RouterError> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(RouterError::LocalInferenceFailed(format!(
            "unexpected HTTP status line '{status_line}'"
        )));
    }
    let code_str = parts.next().ok_or_else(|| {
        RouterError::LocalInferenceFailed(format!("missing status code in '{status_line}'"))
    })?;
    code_str
        .parse::<u16>()
        .map_err(|_| RouterError::LocalInferenceFailed(format!("invalid status code '{code_str}'")))
}

async fn read_fixed_body(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
    expected_len: usize,
) -> Result<Vec<u8>, RouterError> {
    let mut chunk = [0u8; 4096];
    while buf.len() < expected_len {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(RouterError::LocalInferenceFailed(format!(
                "truncated HTTP body: expected {expected_len} bytes, got {}",
                buf.len()
            )));
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    buf.truncate(expected_len);
    Ok(buf)
}

async fn read_until_eof(stream: &mut TcpStream, mut buf: Vec<u8>) -> Result<Vec<u8>, RouterError> {
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    Ok(buf)
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
) -> Result<Vec<u8>, RouterError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut scratch = [0u8; 4096];

    loop {
        let line_end = loop {
            if let Some(rel_pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel_pos;
            }
            let read = stream.read(&mut scratch).await?;
            if read == 0 {
                return Err(RouterError::LocalInferenceFailed(
                    "unexpected EOF in chunked HTTP response size line".to_string(),
                ));
            }
            buf.extend_from_slice(&scratch[..read]);
        };

        let size_line = String::from_utf8_lossy(&buf[cursor..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or_default().trim();
        let chunk_size = usize::from_str_radix(size_hex, 16).map_err(|_| {
            RouterError::LocalInferenceFailed(format!("invalid chunk size '{size_hex}'"))
        })?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            break;
        }

        while buf.len() < cursor + chunk_size + 2 {
            let read = stream.read(&mut scratch).await?;
            if read == 0 {
                return Err(RouterError::LocalInferenceFailed(
                    "unexpected EOF inside HTTP chunk payload".to_string(),
                ));
            }
            buf.extend_from_slice(&scratch[..read]);
        }

        out.extend_from_slice(&buf[cursor..cursor + chunk_size]);
        if &buf[cursor + chunk_size..cursor + chunk_size + 2] != b"\r\n" {
            return Err(RouterError::LocalInferenceFailed(
                "missing CRLF after HTTP chunk payload".to_string(),
            ));
        }
        cursor += chunk_size + 2;

        if cursor > 8192 {
            buf.drain(..cursor);
            cursor = 0;
        }
    }

    Ok(out)
}

#[derive(Debug, Deserialize)]
struct RawChatCompletion {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<RawChatChoice>,
    #[serde(default)]
    usage: RawUsage,
}

#[derive(Debug, Deserialize)]
struct RawChatChoice {
    message: RawChatMessage,
}

#[derive(Debug, Deserialize)]
struct RawChatMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct RawInlineCompletion {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<RawInlineChoice>,
    #[serde(default)]
    usage: RawUsage,
}

#[derive(Debug, Deserialize)]
struct RawInlineChoice {
    text: String,
}

#[derive(Debug, Default, Deserialize)]
struct RawUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<RawPromptTokenDetails>,
    #[serde(default)]
    completion_tokens_details: Option<RawCompletionTokenDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct RawPromptTokenDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Default, Deserialize)]
struct RawCompletionTokenDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

impl RawUsage {
    fn into_turn_usage(self, stage: &str) -> TurnUsage {
        TurnUsage {
            stage: stage.to_string(),
            input_tokens: self.prompt_tokens,
            cached_read_tokens: self
                .prompt_tokens_details
                .map(|details| details.cached_tokens)
                .unwrap_or(0),
            cache_write_tokens: 0,
            output_tokens: self.completion_tokens,
            thinking_tokens: self
                .completion_tokens_details
                .map(|details| details.reasoning_tokens)
                .unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airgap::AirGappedSession;
    use crate::budget::{HardBudgetBreaker, ProviderKind};
    use crate::local::{LocalBackend, LocalInferenceScheduler};
    use tokio::net::TcpListener;

    async fn spawn_mock_openai_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock openai listener");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");

        let handle = tokio::spawn(async move {
            // Serve 4 requests (direct chat, direct inline, plus 2 from AirGappedSession cycle)
            for _ in 0..4 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 2048];
                    let header_end = loop {
                        if let Some(pos) = find_header_end(&buf) {
                            break pos;
                        }
                        let n = socket.read(&mut tmp).await.expect("read req");
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    };

                    let header_str = String::from_utf8_lossy(&buf[..header_end]);
                    let first_line = header_str.lines().next().unwrap_or_default().to_string();
                    let content_length = header_str
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + 4 + content_length {
                        let n = socket.read(&mut tmp).await.expect("read body");
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let req_body: serde_json::Value = serde_json::from_slice(
                        &buf[header_end + 4..header_end + 4 + content_length],
                    )
                    .expect("valid json request");

                    if first_line.starts_with("POST /v1/completions ") {
                        let model = req_body["model"].as_str().unwrap_or("zeta-2.1-local");
                        let resp_json = serde_json::json!({
                            "model": model,
                            "choices": [{ "text": " -> bool { true }" }],
                            "usage": {
                                "prompt_tokens": 120,
                                "completion_tokens": 18,
                                "prompt_tokens_details": { "cached_tokens": 80 },
                                "completion_tokens_details": { "reasoning_tokens": 4 }
                            }
                        });
                        let body = serde_json::to_vec(&resp_json).expect("serialize");
                        // Respond with chunked transfer encoding to exercise chunked decoder.
                        let chunk1 = &body[..body.len() / 2];
                        let chunk2 = &body[body.len() / 2..];
                        let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                        socket.write_all(headers.as_bytes()).await.expect("write");
                        socket
                            .write_all(format!("{:x}\r\n", chunk1.len()).as_bytes())
                            .await
                            .expect("write");
                        socket.write_all(chunk1).await.expect("write");
                        socket.write_all(b"\r\n").await.expect("write");
                        socket
                            .write_all(format!("{:x}\r\n", chunk2.len()).as_bytes())
                            .await
                            .expect("write");
                        socket.write_all(chunk2).await.expect("write");
                        socket.write_all(b"\r\n0\r\n\r\n").await.expect("write");
                    } else if first_line.starts_with("POST /v1/chat/completions ") {
                        let model = req_body["model"].as_str().unwrap_or("qwen3-32b-local");
                        let resp_json = serde_json::json!({
                            "model": model,
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "pub fn ok() -> bool { true }\n"
                                }
                            }],
                            "usage": {
                                "prompt_tokens": 400,
                                "completion_tokens": 42,
                                "prompt_tokens_details": { "cached_tokens": 250 },
                                "completion_tokens_details": { "reasoning_tokens": 15 }
                            }
                        });
                        let body = serde_json::to_vec(&resp_json).expect("serialize");
                        let headers = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        socket.write_all(headers.as_bytes()).await.expect("write");
                        socket.write_all(&body).await.expect("write");
                    }
                    socket.shutdown().await.expect("shutdown mock socket");
                });
            }
        });

        (endpoint, handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openai_compat_http_client_and_airgapped_session_roundtrip() {
        let (endpoint, server_handle) = spawn_mock_openai_server().await;
        let client = OpenAiCompatHttpClient::new(&endpoint).expect("valid endpoint");

        let chat = client
            .chat_completion("qwen3-32b-local", "sys", "implement ok")
            .await
            .expect("chat completion succeeds");
        assert_eq!(chat.content, "pub fn ok() -> bool { true }\n");
        assert_eq!(chat.usage.input_tokens, 400);
        assert_eq!(chat.usage.cached_read_tokens, 250);
        assert_eq!(chat.usage.output_tokens, 42);
        assert_eq!(chat.usage.thinking_tokens, 15);

        let inline = client
            .inline_completion("zeta-2.1-local", "pub fn ok()")
            .await
            .expect("chunked inline completion succeeds");
        assert_eq!(inline.text, " -> bool { true }");
        assert_eq!(inline.usage.input_tokens, 120);
        assert_eq!(inline.usage.cached_read_tokens, 80);
        assert_eq!(inline.usage.output_tokens, 18);
        assert_eq!(inline.usage.thinking_tokens, 4);

        let provider = HttpLocalModelProvider::new(client);
        let scheduler = LocalInferenceScheduler::new(
            LocalBackend::LlamaCpp {
                endpoint: endpoint.clone(),
                continuous_batching: true,
            },
            1,
        );
        let mut session = AirGappedSession::new(scheduler, provider);
        let report = session
            .run_coding_and_verify_cycle(
                "src/lib.rs",
                "pub fn ok()",
                "Implement ok() returning true",
                |patch| patch.updated_content.contains("pub fn ok() -> bool"),
            )
            .expect("air-gapped http cycle succeeds");
        assert!(report.verification_passed);
        assert_eq!(report.prediction.insert_text, " -> bool { true }");
        assert_eq!(report.prediction.model_id, "zeta-2.1-local");
        assert_eq!(report.patch.model_id, "qwen3-32b-local");

        // Feed the real HTTP TurnUsage into HardBudgetBreaker.
        let mut breaker = HardBudgetBreaker::new(1.00, 5.00).expect("valid budget");
        let chat_cost = breaker.record_usage(ProviderKind::OpenAi, &chat.usage);
        let inline_cost = breaker.record_usage(ProviderKind::Local, &inline.usage);
        assert!(chat_cost > 0.0);
        assert_eq!(inline_cost, 0.0);
        assert_eq!(breaker.turns_recorded, 2);
        assert_eq!(breaker.total_thinking_tokens, 19);

        server_handle.await.expect("server completes");
    }
}
