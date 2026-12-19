use crate::airgap::{InlineEditPrediction, LocalModelProvider, LocalPatchProposal};
use crate::budget::{
    HardBudgetBreaker, ModelRoute, ProviderKind, TurnUsage, WorkloadRole, route_for_role,
};
use crate::error::RouterError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::rustls::pki_types::ServerName;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 30;
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 4096;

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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HttpScheme {
    Http,
    Https,
}

impl HttpScheme {
    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

#[derive(Clone)]
pub struct OpenAiCompatHttpClient {
    parsed: ParsedHttpEndpoint,
    api_key: Option<String>,
    timeout: Duration,
}

impl fmt::Debug for OpenAiCompatHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatHttpClient")
            .field("endpoint", &self.parsed.endpoint)
            .field("scheme", &self.parsed.scheme)
            .field("connect_addr", &self.parsed.connect_addr)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("timeout", &self.timeout)
            .finish()
    }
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
        let parsed = parse_http_endpoint(&raw)?;
        Ok(Self {
            parsed,
            api_key: None,
            timeout,
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        if key.trim().is_empty() {
            self.api_key = None;
        } else {
            self.api_key = Some(key);
        }
        self
    }

    pub fn endpoint(&self) -> &str {
        &self.parsed.endpoint
    }

    pub fn scheme(&self) -> HttpScheme {
        self.parsed.scheme
    }

    pub fn uses_tls(&self) -> bool {
        self.parsed.scheme == HttpScheme::Https
    }

    pub fn host(&self) -> &str {
        &self.parsed.host
    }

    pub fn connect_addr(&self) -> &str {
        &self.parsed.connect_addr
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    fn resolve_api_path(&self, suffix: &str) -> String {
        self.parsed.resolve_api_path(suffix)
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
        if let Some(api_key) = self.api_key.as_deref() {
            let auth_header = format!("Bearer {api_key}");
            let headers = [("Authorization", auth_header.as_str())];
            post_json_with_headers(&self.parsed, path, &headers, payload, self.timeout).await
        } else {
            post_json_with_headers(&self.parsed, path, &[], payload, self.timeout).await
        }
    }
}

#[derive(Clone)]
pub struct AnthropicCompatHttpClient {
    pub endpoint: String,
    pub api_key: String,
    pub timeout_ms: u64,
    pub anthropic_version: String,
}

impl fmt::Debug for AnthropicCompatHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicCompatHttpClient")
            .field("endpoint", &self.endpoint)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    "[EMPTY]"
                } else {
                    "[REDACTED]"
                },
            )
            .field("timeout_ms", &self.timeout_ms)
            .field("anthropic_version", &self.anthropic_version)
            .finish()
    }
}

impl AnthropicCompatHttpClient {
    pub fn new(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            api_key: api_key.into(),
            timeout_ms: DEFAULT_TIMEOUT_SECS * 1000,
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
        }
    }

    pub fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn parsed_endpoint_info(&self) -> Result<(HttpScheme, String, String), RouterError> {
        let parsed = parse_http_endpoint(&self.endpoint)?;
        Ok((parsed.scheme, parsed.host, parsed.connect_addr))
    }

    pub async fn messages(
        &self,
        model_id: &str,
        system_prefix: &str,
        user_prompt: &str,
        max_tokens: u32,
    ) -> Result<ChatCompletionResponse, RouterError> {
        let parsed_endpoint = parse_http_endpoint(&self.endpoint)?;
        let path = parsed_endpoint.resolve_api_path("/messages");
        let payload = serde_json::json!({
            "model": model_id,
            "max_tokens": max_tokens,
            "system": [
                {
                    "type": "text",
                    "text": system_prefix,
                    "cache_control": { "type": "ephemeral" }
                }
            ],
            "messages": [
                { "role": "user", "content": user_prompt }
            ]
        });
        let headers = [
            ("x-api-key", self.api_key.as_str()),
            ("anthropic-version", self.anthropic_version.as_str()),
        ];
        let body = post_json_with_headers(
            &parsed_endpoint,
            &path,
            &headers,
            &payload,
            Duration::from_millis(self.timeout_ms),
        )
        .await?;
        let parsed: RawAnthropicMessageResponse = serde_json::from_slice(&body)?;
        let content = parsed
            .content
            .into_iter()
            .next()
            .and_then(|block| block.text)
            .ok_or_else(|| {
                RouterError::LocalInferenceFailed(
                    "anthropic messages response missing content[0].text".to_string(),
                )
            })?;

        Ok(ChatCompletionResponse {
            content,
            model: parsed.model.unwrap_or_else(|| model_id.to_string()),
            usage: parsed.usage.into_turn_usage("anthropic_messages"),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct UnifiedModelRouter {
    pub air_gapped: bool,
    pub local_client: Option<OpenAiCompatHttpClient>,
    pub openai_client: Option<OpenAiCompatHttpClient>,
    pub anthropic_client: Option<AnthropicCompatHttpClient>,
}

impl UnifiedModelRouter {
    pub async fn dispatch_chat(
        &self,
        role: WorkloadRole,
        stage: &str,
        system_prefix: &str,
        user_prompt: &str,
        budget: &mut HardBudgetBreaker,
    ) -> Result<ChatCompletionResponse, RouterError> {
        let route = route_for_role(role, self.air_gapped);
        self.dispatch_route(&route, stage, system_prefix, user_prompt, budget)
            .await
    }

    /// Executes a resolved [`ModelRoute`] while enforcing air-gap egress denial and budget caps.
    pub async fn dispatch_route(
        &self,
        route: &ModelRoute,
        stage: &str,
        system_prefix: &str,
        user_prompt: &str,
        budget: &mut HardBudgetBreaker,
    ) -> Result<ChatCompletionResponse, RouterError> {
        budget.check_before_dispatch(0.01)?;

        match route.provider {
            ProviderKind::Local => {
                let client = self.local_client.as_ref().ok_or_else(|| {
                    RouterError::LocalInferenceFailed(
                        "local_client is not configured for local route".to_string(),
                    )
                })?;
                let mut response = client
                    .chat_completion(&route.model_id, system_prefix, user_prompt)
                    .await?;
                response.usage.stage = stage.to_string();
                budget.record_usage(ProviderKind::Local, &response.usage);
                Ok(response)
            }
            ProviderKind::Anthropic => {
                if self.air_gapped {
                    return Err(RouterError::AirGappedEgressDenied {
                        provider: "Anthropic".to_string(),
                    });
                }
                let client = self.anthropic_client.as_ref().ok_or_else(|| {
                    RouterError::LocalInferenceFailed(
                        "anthropic_client is not configured for Anthropic route".to_string(),
                    )
                })?;
                let mut response = client
                    .messages(
                        &route.model_id,
                        system_prefix,
                        user_prompt,
                        DEFAULT_ANTHROPIC_MAX_TOKENS,
                    )
                    .await?;
                response.usage.stage = stage.to_string();
                budget.record_usage(ProviderKind::Anthropic, &response.usage);
                Ok(response)
            }
            ProviderKind::OpenAi => {
                if self.air_gapped {
                    return Err(RouterError::AirGappedEgressDenied {
                        provider: "OpenAi".to_string(),
                    });
                }
                let client = self.openai_client.as_ref().ok_or_else(|| {
                    RouterError::LocalInferenceFailed(
                        "openai_client (OpenAi) is not configured for OpenAi route".to_string(),
                    )
                })?;
                let mut response = client
                    .chat_completion(&route.model_id, system_prefix, user_prompt)
                    .await?;
                response.usage.stage = stage.to_string();
                budget.record_usage(ProviderKind::OpenAi, &response.usage);
                Ok(response)
            }
            other => {
                if self.air_gapped {
                    return Err(RouterError::AirGappedEgressDenied {
                        provider: format!("{other:?}"),
                    });
                }
                Err(RouterError::LocalInferenceFailed(format!(
                    "unsupported model route provider '{other:?}' for model '{}'",
                    route.model_id
                )))
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedHttpEndpoint {
    scheme: HttpScheme,
    endpoint: String,
    host: String,
    connect_addr: String,
    host_header: String,
    base_path: String,
}

impl ParsedHttpEndpoint {
    fn resolve_api_path(&self, suffix: &str) -> String {
        if self.base_path.is_empty() {
            format!("/v1{suffix}")
        } else if self.base_path.ends_with("/v1") {
            format!("{}{suffix}", self.base_path)
        } else {
            format!("{}/v1{suffix}", self.base_path)
        }
    }
}

fn is_localhost_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|addr| addr.is_loopback())
        .unwrap_or(false)
}

fn parse_http_endpoint(endpoint: &str) -> Result<ParsedHttpEndpoint, RouterError> {
    let trimmed = endpoint.trim().trim_end_matches('/').to_string();
    let (scheme, without_scheme) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (HttpScheme::Https, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (HttpScheme::Http, rest)
    } else {
        return Err(RouterError::LocalInferenceFailed(format!(
            "unsupported endpoint scheme in '{trimmed}' (expected https:// or http://localhost)"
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

    let (host, connect_addr) = parse_host_and_connect_addr(authority, scheme.default_port())?;
    if scheme == HttpScheme::Http && !is_localhost_host(&host) {
        return Err(RouterError::InsecureRemoteEndpoint { endpoint: trimmed });
    }
    let host_header = authority.to_string();
    let base_path = raw_path.trim_end_matches('/').to_string();

    Ok(ParsedHttpEndpoint {
        scheme,
        endpoint: trimmed,
        host,
        connect_addr,
        host_header,
        base_path,
    })
}

pub fn build_tls_client_config() -> Result<Arc<ClientConfig>, RouterError> {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| RouterError::TlsError {
            endpoint: "tls_config".to_string(),
            detail: err.to_string(),
        })?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

pub fn resolve_tls_server_name(host: &str) -> Result<ServerName<'static>, RouterError> {
    ServerName::try_from(host.to_string()).map_err(|err| RouterError::TlsError {
        endpoint: host.to_string(),
        detail: format!("invalid TLS server name '{host}': {err}"),
    })
}

async fn write_and_read_http<S>(
    stream: &mut S,
    request_head: &[u8],
    body: &[u8],
) -> Result<HttpRawResponse, RouterError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(request_head).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    read_http_response(stream).await
}

async fn post_json_with_headers(
    endpoint: &ParsedHttpEndpoint,
    path: &str,
    extra_headers: &[(&str, &str)],
    payload: &serde_json::Value,
    timeout_duration: Duration,
) -> Result<Vec<u8>, RouterError> {
    let json_bytes = serde_json::to_vec(payload)?;
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        endpoint.host_header,
        json_bytes.len()
    );
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    let scheme = endpoint.scheme;
    let endpoint_label = endpoint.endpoint.clone();
    let host = endpoint.host.clone();
    let connect_addr = endpoint.connect_addr.clone();
    let future = async move {
        let mut tcp_stream = TcpStream::connect(&connect_addr).await?;
        match scheme {
            HttpScheme::Http => {
                write_and_read_http(&mut tcp_stream, request.as_bytes(), &json_bytes).await
            }
            HttpScheme::Https => {
                let tls_config = build_tls_client_config()?;
                let server_name = resolve_tls_server_name(&host)?;
                let connector = TlsConnector::from(tls_config);
                let mut tls_stream =
                    connector
                        .connect(server_name, tcp_stream)
                        .await
                        .map_err(|err| RouterError::TlsError {
                            endpoint: endpoint_label,
                            detail: err.to_string(),
                        })?;
                write_and_read_http(&mut tls_stream, request.as_bytes(), &json_bytes).await
            }
        }
    };

    let response = tokio::time::timeout(timeout_duration, future)
        .await
        .map_err(|_| {
            RouterError::LocalInferenceFailed(format!(
                "HTTP request to '{}' timed out after {}ms",
                endpoint.endpoint,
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

fn parse_host_and_connect_addr(
    authority: &str,
    default_port: u16,
) -> Result<(String, String), RouterError> {
    if authority.starts_with('[') {
        let Some(end_bracket) = authority.find(']') else {
            return Err(RouterError::LocalInferenceFailed(format!(
                "malformed IPv6 host in '{authority}'"
            )));
        };
        let host = &authority[1..end_bracket];
        if host.is_empty() {
            return Err(RouterError::LocalInferenceFailed(format!(
                "missing IPv6 host in '{authority}'"
            )));
        }
        let rest = &authority[end_bracket + 1..];
        if rest.is_empty() {
            return Ok((host.to_string(), format!("{authority}:{default_port}")));
        }
        let Some(port_str) = rest.strip_prefix(':') else {
            return Err(RouterError::LocalInferenceFailed(format!(
                "invalid port suffix in '{authority}'"
            )));
        };
        port_str.parse::<u16>().map_err(|_| {
            RouterError::LocalInferenceFailed(format!("invalid port '{port_str}' in '{authority}'"))
        })?;
        return Ok((host.to_string(), authority.to_string()));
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
        Ok((host.to_string(), authority.to_string()))
    } else {
        Ok((authority.to_string(), format!("{authority}:{default_port}")))
    }
}

struct HttpRawResponse {
    status: u16,
    body: Vec<u8>,
}

async fn read_http_response<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<HttpRawResponse, RouterError> {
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

async fn read_fixed_body<S: AsyncRead + Unpin>(
    stream: &mut S,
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

async fn read_until_eof<S: AsyncRead + Unpin>(
    stream: &mut S,
    mut buf: Vec<u8>,
) -> Result<Vec<u8>, RouterError> {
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

async fn read_chunked_body<S: AsyncRead + Unpin>(
    stream: &mut S,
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

#[derive(Debug, Deserialize)]
struct RawAnthropicMessageResponse {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: Vec<RawAnthropicContentBlock>,
    #[serde(default)]
    usage: RawAnthropicUsage,
}

#[derive(Debug, Deserialize)]
struct RawAnthropicContentBlock {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawAnthropicUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

impl RawAnthropicUsage {
    fn into_turn_usage(self, stage: &str) -> TurnUsage {
        TurnUsage {
            stage: stage.to_string(),
            input_tokens: self.input_tokens,
            cached_read_tokens: self.cache_read_input_tokens,
            cache_write_tokens: self.cache_creation_input_tokens,
            output_tokens: self.output_tokens,
            thinking_tokens: 0,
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_compat_client_unified_router_caching_and_airgap_denial() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock anthropic listener");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");

        let server_handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            let header_end = loop {
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
                let n = socket.read(&mut tmp).await.expect("read req");
                assert!(n > 0, "unexpected EOF reading headers");
                buf.extend_from_slice(&tmp[..n]);
            };

            let header_str = String::from_utf8_lossy(&buf[..header_end]);
            let first_line = header_str.lines().next().unwrap_or_default().to_string();
            assert!(
                first_line.starts_with("POST /v1/messages "),
                "unexpected request line: {first_line}"
            );

            let mut seen_api_key = None;
            let mut seen_version = None;
            let mut content_length = 0usize;
            for line in header_str.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let lower = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_string();
                    if lower == "x-api-key" {
                        seen_api_key = Some(val);
                    } else if lower == "anthropic-version" {
                        seen_version = Some(val);
                    } else if lower == "content-length" {
                        content_length = val.parse::<usize>().unwrap_or(0);
                    }
                }
            }
            assert_eq!(seen_api_key.as_deref(), Some("sk-ant-test-123"));
            assert_eq!(seen_version.as_deref(), Some("2023-06-01"));

            while buf.len() < header_end + 4 + content_length {
                let n = socket.read(&mut tmp).await.expect("read body");
                assert!(n > 0, "unexpected EOF reading body");
                buf.extend_from_slice(&tmp[..n]);
            }

            let req_body: serde_json::Value =
                serde_json::from_slice(&buf[header_end + 4..header_end + 4 + content_length])
                    .expect("valid json request");
            assert_eq!(req_body["model"], "claude-opus");
            assert_eq!(req_body["system"][0]["cache_control"]["type"], "ephemeral");
            assert_eq!(req_body["system"][0]["text"], "static-zone1-prefix");
            assert_eq!(req_body["messages"][0]["role"], "user");
            assert_eq!(req_body["messages"][0]["content"], "plan refactor");

            let resp_json = serde_json::json!({
                "id": "msg_01",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus",
                "content": [
                    { "type": "text", "text": "Plan step 1: extract helper" }
                ],
                "usage": {
                    "input_tokens": 1200,
                    "output_tokens": 85,
                    "cache_read_input_tokens": 900,
                    "cache_creation_input_tokens": 150
                }
            });
            let body = serde_json::to_vec(&resp_json).expect("serialize");
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.expect("write");
            socket.write_all(&body).await.expect("write");
            socket.shutdown().await.expect("shutdown mock socket");
        });

        let anthropic_client =
            AnthropicCompatHttpClient::new(&endpoint, "sk-ant-test-123").with_timeout(5_000);
        let router = UnifiedModelRouter {
            air_gapped: false,
            local_client: None,
            openai_client: None,
            anthropic_client: Some(anthropic_client.clone()),
        };

        let mut budget = HardBudgetBreaker::new(2.00, 10.00).expect("valid budget");
        let resp = router
            .dispatch_chat(
                WorkloadRole::DeepPlanning,
                "plan",
                "static-zone1-prefix",
                "plan refactor",
                &mut budget,
            )
            .await
            .expect("anthropic dispatch succeeds");
        assert_eq!(resp.content, "Plan step 1: extract helper");
        assert_eq!(resp.model, "claude-opus");
        assert_eq!(resp.usage.input_tokens, 1200);
        assert_eq!(resp.usage.cached_read_tokens, 900);
        assert_eq!(resp.usage.cache_write_tokens, 150);
        assert_eq!(resp.usage.output_tokens, 85);
        assert_eq!(budget.turns_recorded, 1);
        assert!(budget.task_spent_usd > 0.0);

        // Air-gapped hard denial on cloud routes.
        let airgapped_router = UnifiedModelRouter {
            air_gapped: true,
            local_client: None,
            openai_client: None,
            anthropic_client: Some(anthropic_client),
        };
        let cloud_route = route_for_role(WorkloadRole::DeepPlanning, false);
        let denied = airgapped_router
            .dispatch_route(
                &cloud_route,
                "plan",
                "static-zone1-prefix",
                "plan refactor",
                &mut budget,
            )
            .await;
        assert!(matches!(
            denied,
            Err(RouterError::AirGappedEgressDenied { ref provider }) if provider == "Anthropic"
        ));

        // Unsupported provider (OpenAI FastApply without a wired OpenAI client) returns descriptive error.
        let unsupported = router
            .dispatch_chat(
                WorkloadRole::FastApply,
                "apply",
                "sys",
                "patch",
                &mut budget,
            )
            .await;
        assert!(matches!(
            unsupported,
            Err(RouterError::LocalInferenceFailed(ref msg)) if msg.contains("OpenAi")
        ));

        server_handle.await.expect("server completes");
    }

    #[test]
    fn https_endpoints_configure_tls_and_remote_plain_http_is_rejected() {
        let openai_cloud = OpenAiCompatHttpClient::new("https://api.openai.com/v1")
            .expect("https openai endpoint parses");
        assert!(openai_cloud.uses_tls());
        assert_eq!(openai_cloud.host(), "api.openai.com");
        assert_eq!(openai_cloud.connect_addr(), "api.openai.com:443");
        assert_eq!(
            openai_cloud.resolve_api_path("/chat/completions"),
            "/v1/chat/completions"
        );

        let custom_port = OpenAiCompatHttpClient::new("https://proxy.example.com:8443/custom")
            .expect("custom https port parses");
        assert!(custom_port.uses_tls());
        assert_eq!(custom_port.connect_addr(), "proxy.example.com:8443");
        assert_eq!(
            custom_port.resolve_api_path("/chat/completions"),
            "/custom/v1/chat/completions"
        );

        let anthropic = AnthropicCompatHttpClient::new("https://api.anthropic.com", "sk-secret");
        let (scheme, host, connect_addr) = anthropic
            .parsed_endpoint_info()
            .expect("anthropic https endpoint parses");
        assert_eq!(scheme, HttpScheme::Https);
        assert_eq!(host, "api.anthropic.com");
        assert_eq!(connect_addr, "api.anthropic.com:443");

        let tls_config = build_tls_client_config().expect("tls config builds");
        assert_eq!(tls_config.alpn_protocols, vec![b"http/1.1".to_vec()]);
        assert!(resolve_tls_server_name("api.anthropic.com").is_ok());
        assert!(resolve_tls_server_name("127.0.0.1").is_ok());

        for local_url in [
            "http://127.0.0.1:8080",
            "http://localhost:11434/v1",
            "http://[::1]:8080",
        ] {
            let local_client =
                OpenAiCompatHttpClient::new(local_url).expect("localhost plain http allowed");
            assert!(!local_client.uses_tls());
        }

        for remote_http in ["http://api.openai.com/v1", "http://api.anthropic.com"] {
            let err = OpenAiCompatHttpClient::new(remote_http)
                .expect_err("non-localhost plain http must fail closed");
            assert!(
                matches!(err, RouterError::InsecureRemoteEndpoint { .. }),
                "expected InsecureRemoteEndpoint, got {err:?}"
            );
        }

        let redacted_openai = format!("{:?}", openai_cloud.with_api_key("sk-live-secret-999"));
        assert!(!redacted_openai.contains("sk-live-secret-999"));
        assert!(redacted_openai.contains("[REDACTED]"));

        let redacted_anthropic = format!("{anthropic:?}");
        assert!(!redacted_anthropic.contains("sk-secret"));
        assert!(redacted_anthropic.contains("[REDACTED]"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openai_router_sends_bearer_token_and_records_budget() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock openai auth listener");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");

        let server_handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            let header_end = loop {
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
                let n = socket.read(&mut tmp).await.expect("read req");
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            };
            let header_str = String::from_utf8_lossy(&buf[..header_end]);
            let mut seen_auth = None;
            let mut content_length = 0usize;
            for line in header_str.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let lower = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_string();
                    if lower == "authorization" {
                        seen_auth = Some(val);
                    } else if lower == "content-length" {
                        content_length = val.parse::<usize>().unwrap_or(0);
                    }
                }
            }
            assert_eq!(seen_auth.as_deref(), Some("Bearer sk-openai-test-42"));
            while buf.len() < header_end + 4 + content_length {
                let n = socket.read(&mut tmp).await.expect("read body");
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            }
            let resp_json = serde_json::json!({
                "model": "gpt-4.1-mini",
                "choices": [{ "message": { "role": "assistant", "content": "OpenAI reply ok" } }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 20 }
            });
            let body = serde_json::to_vec(&resp_json).expect("serialize");
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.expect("write");
            socket.write_all(&body).await.expect("write");
            socket.shutdown().await.expect("shutdown");
        });

        let openai_client = OpenAiCompatHttpClient::new(&endpoint)
            .expect("valid endpoint")
            .with_api_key("sk-openai-test-42");
        let router = UnifiedModelRouter {
            air_gapped: false,
            local_client: None,
            openai_client: Some(openai_client),
            anthropic_client: None,
        };
        let mut budget = HardBudgetBreaker::new(2.00, 10.00).expect("budget");
        let route = route_for_role(WorkloadRole::FastApply, false);
        let response = router
            .dispatch_route(&route, "mutate", "sys", "apply edit", &mut budget)
            .await
            .expect("openai route dispatch");
        assert_eq!(response.content, "OpenAI reply ok");
        assert_eq!(budget.turns_recorded, 1);
        assert!(budget.task_spent_usd > 0.0);

        server_handle.await.expect("server completes");
    }
}
