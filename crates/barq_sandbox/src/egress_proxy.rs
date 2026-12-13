use crate::error::SandboxError;
use crate::policy::SandboxPolicy;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const MAX_PROXY_HEADER_BYTES: usize = 64 * 1024;
const BLOCKED_BODY: &[u8] = b"blocked by barq egress proxy";

#[derive(Debug, Clone, Default)]
pub struct SecretBroker {
    host_headers: BTreeMap<String, Vec<(String, String)>>,
}

impl SecretBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_host_header(
        &mut self,
        host: impl AsRef<str>,
        header_name: impl Into<String>,
        header_value: impl Into<String>,
    ) {
        let normalized = normalize_hostname(host.as_ref());
        self.host_headers
            .entry(normalized)
            .or_default()
            .push((header_name.into(), header_value.into()));
    }

    pub fn with_host_header(
        mut self,
        host: impl AsRef<str>,
        header_name: impl Into<String>,
        header_value: impl Into<String>,
    ) -> Self {
        self.insert_host_header(host, header_name, header_value);
        self
    }

    pub fn headers_for_host(&self, host: &str) -> &[(String, String)] {
        let normalized = normalize_hostname(host);
        self.host_headers
            .get(&normalized)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

pub struct EgressProxyServer {
    addr: SocketAddr,
    allowed_count: Arc<AtomicUsize>,
    blocked_count: Arc<AtomicUsize>,
    task: Option<JoinHandle<()>>,
}

impl EgressProxyServer {
    pub async fn start(policy: SandboxPolicy, broker: SecretBroker) -> Result<Self, SandboxError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let allowed_count = Arc::new(AtomicUsize::new(0));
        let blocked_count = Arc::new(AtomicUsize::new(0));

        let shared_policy = Arc::new(policy);
        let shared_broker = Arc::new(broker);
        let allowed_ref = Arc::clone(&allowed_count);
        let blocked_ref = Arc::clone(&blocked_count);

        let task = tokio::spawn(async move {
            loop {
                let (client_stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let policy_clone = Arc::clone(&shared_policy);
                let broker_clone = Arc::clone(&shared_broker);
                let allowed_clone = Arc::clone(&allowed_ref);
                let blocked_clone = Arc::clone(&blocked_ref);

                tokio::spawn(async move {
                    if let Err(err) = handle_proxy_connection(
                        client_stream,
                        &policy_clone,
                        &broker_clone,
                        &allowed_clone,
                        &blocked_clone,
                    )
                    .await
                    {
                        tracing::error_placeholder_free_noop(err);
                    }
                });
            }
        });

        Ok(Self {
            addr,
            allowed_count,
            blocked_count,
            task: Some(task),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn allowed_count(&self) -> usize {
        self.allowed_count.load(Ordering::SeqCst)
    }

    pub fn blocked_count(&self) -> usize {
        self.blocked_count.load(Ordering::SeqCst)
    }

    pub fn shutdown(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for EgressProxyServer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

mod tracing {
    use super::SandboxError;

    pub(super) fn error_placeholder_free_noop(_err: SandboxError) {}
}

async fn handle_proxy_connection(
    mut client_stream: TcpStream,
    policy: &SandboxPolicy,
    broker: &SecretBroker,
    allowed_count: &AtomicUsize,
    blocked_count: &AtomicUsize,
) -> Result<(), SandboxError> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buffer.len() >= MAX_PROXY_HEADER_BYTES {
            write_simple_response(
                &mut client_stream,
                "431 Request Header Fields Too Large",
                b"proxy request headers exceeded 64 KiB",
            )
            .await?;
            return Ok(());
        }
        let read = client_stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let header_text = String::from_utf8_lossy(&buffer[..header_end]);
    let mut remainder = buffer[header_end + 4..].to_vec();
    let mut lines = header_text.split("\r\n");

    let request_line = lines
        .next()
        .ok_or_else(|| SandboxError::ProxyError("missing HTTP request line".to_string()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| SandboxError::ProxyError("missing HTTP method".to_string()))?;
    let raw_target = parts
        .next()
        .ok_or_else(|| SandboxError::ProxyError("missing HTTP request target".to_string()))?;
    let version = parts.next().unwrap_or("HTTP/1.1");

    let mut raw_headers: Vec<(String, String)> = Vec::new();
    let mut host_header_value: Option<String> = None;
    let mut content_length: usize = 0;

    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let trimmed_name = name.trim();
            let trimmed_value = value.trim();
            if trimmed_name.eq_ignore_ascii_case("host") {
                host_header_value = Some(trimmed_value.to_string());
            } else if trimmed_name.eq_ignore_ascii_case("content-length") {
                content_length = trimmed_value.parse::<usize>().unwrap_or(0);
            }
            raw_headers.push((trimmed_name.to_string(), trimmed_value.to_string()));
        }
    }

    let (authority, origin_target) = if let Some(after_scheme) = strip_http_scheme(raw_target) {
        match after_scheme.find('/') {
            Some(slash_idx) => (
                after_scheme[..slash_idx].to_string(),
                after_scheme[slash_idx..].to_string(),
            ),
            None => (after_scheme.to_string(), "/".to_string()),
        }
    } else if method.eq_ignore_ascii_case("CONNECT") {
        (raw_target.to_string(), "/".to_string())
    } else {
        let host = host_header_value.clone().ok_or_else(|| {
            SandboxError::ProxyError("origin-form request missing Host header".to_string())
        })?;
        (host, raw_target.to_string())
    };

    let (hostname, connect_addr) = parse_authority(&authority)?;
    if policy.check_egress_host(&hostname).is_err() {
        blocked_count.fetch_add(1, Ordering::SeqCst);
        write_simple_response(&mut client_stream, "403 Forbidden", BLOCKED_BODY).await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        blocked_count.fetch_add(1, Ordering::SeqCst);
        write_simple_response(
            &mut client_stream,
            "405 Method Not Allowed",
            b"CONNECT tunneling is not enabled in barq egress proxy",
        )
        .await?;
        return Ok(());
    }

    while remainder.len() < content_length {
        let read = client_stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        remainder.extend_from_slice(&chunk[..read]);
    }
    if remainder.len() > content_length {
        remainder.truncate(content_length);
    }

    let mut upstream = TcpStream::connect(&connect_addr).await?;
    allowed_count.fetch_add(1, Ordering::SeqCst);

    let injected_headers = broker.headers_for_host(&hostname);
    let mut outbound = format!("{method} {origin_target} {version}\r\n");

    let mut wrote_host = false;
    for (name, value) in &raw_headers {
        if name.to_ascii_lowercase().starts_with("proxy-")
            || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if injected_headers
            .iter()
            .any(|(inj_name, _)| inj_name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        if name.eq_ignore_ascii_case("host") {
            wrote_host = true;
        }
        outbound.push_str(&format!("{name}: {value}\r\n"));
    }

    if !wrote_host {
        outbound.push_str(&format!("Host: {authority}\r\n"));
    }
    for (inj_name, inj_value) in injected_headers {
        outbound.push_str(&format!("{inj_name}: {inj_value}\r\n"));
    }
    outbound.push_str("Connection: close\r\n\r\n");

    upstream.write_all(outbound.as_bytes()).await?;
    if !remainder.is_empty() {
        upstream.write_all(&remainder).await?;
    }
    upstream.flush().await?;

    tokio::io::copy(&mut upstream, &mut client_stream).await?;
    client_stream.shutdown().await?;
    Ok(())
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    body: &[u8],
) -> Result<(), SandboxError> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    stream.shutdown().await?;
    Ok(())
}

fn strip_http_scheme(target: &str) -> Option<&str> {
    let prefix = target.get(..7)?;
    if prefix.eq_ignore_ascii_case("http://") {
        Some(&target[7..])
    } else {
        None
    }
}

fn normalize_hostname(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if let Some(stripped) = trimmed.strip_prefix('[') {
        if let Some(end_bracket) = stripped.find(']') {
            return stripped[..end_bracket].to_string();
        }
    }
    if let Some((host, _port)) = trimmed.rsplit_once(':') {
        if !host.contains(':') {
            return host.to_string();
        }
    }
    trimmed
}

fn parse_authority(authority: &str) -> Result<(String, String), SandboxError> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return Err(SandboxError::ProxyError("empty authority".to_string()));
    }

    if let Some(after_open) = trimmed.strip_prefix('[') {
        let Some(end_bracket) = after_open.find(']') else {
            return Err(SandboxError::ProxyError(format!(
                "malformed IPv6 authority '{trimmed}'"
            )));
        };
        let host = after_open[..end_bracket].to_ascii_lowercase();
        let rest = &after_open[end_bracket + 1..];
        let connect_addr = if rest.is_empty() {
            format!("[{host}]:80")
        } else if let Some(port_str) = rest.strip_prefix(':') {
            port_str.parse::<u16>().map_err(|_| {
                SandboxError::ProxyError(format!("invalid port '{port_str}' in '{trimmed}'"))
            })?;
            format!("[{host}]:{port_str}")
        } else {
            return Err(SandboxError::ProxyError(format!(
                "invalid authority suffix '{rest}'"
            )));
        };
        return Ok((host, connect_addr));
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if host.is_empty() {
            return Err(SandboxError::ProxyError(format!(
                "missing host in authority '{trimmed}'"
            )));
        }
        port_str.parse::<u16>().map_err(|_| {
            SandboxError::ProxyError(format!("invalid port '{port_str}' in '{trimmed}'"))
        })?;
        Ok((host.to_ascii_lowercase(), format!("{host}:{port_str}")))
    } else {
        Ok((trimmed.to_ascii_lowercase(), format!("{trimmed}:80")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    #[tokio::test]
    async fn egress_proxy_blocks_disallowed_hosts_and_injects_host_scoped_secrets() {
        let workspace = TempDir::new().expect("workspace");
        let sandbox_home = TempDir::new().expect("sandbox home");
        let mut policy =
            SandboxPolicy::for_workspace(workspace.path(), sandbox_home.path()).expect("policy");
        policy.allowed_egress_hosts.insert("127.0.0.1".to_string());

        let broker = SecretBroker::new().with_host_header(
            "127.0.0.1",
            "Authorization",
            "Bearer host-only-secret",
        );
        let proxy = EgressProxyServer::start(policy, broker)
            .await
            .expect("start egress proxy");

        // 1. Non-allowlisted host gets 403 Forbidden without opening upstream connection.
        let mut blocked_stream = TcpStream::connect(proxy.addr())
            .await
            .expect("connect proxy for blocked request");
        blocked_stream
            .write_all(
                b"GET http://evil.example.com/steal HTTP/1.1\r\nHost: evil.example.com\r\nProxy-Connection: keep-alive\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write blocked request");
        let mut blocked_resp = Vec::new();
        blocked_stream
            .read_to_end(&mut blocked_resp)
            .await
            .expect("read blocked response");
        let blocked_text = String::from_utf8_lossy(&blocked_resp);
        assert!(
            blocked_text.starts_with("HTTP/1.1 403 Forbidden"),
            "unexpected blocked response: {blocked_text}"
        );
        assert!(blocked_text.contains("blocked by barq egress proxy"));
        assert_eq!(proxy.blocked_count(), 1);
        assert_eq!(proxy.allowed_count(), 0);

        // 2. Allowlisted 127.0.0.1 upstream receives origin-form path + injected secret header while Proxy-* headers are stripped.
        let upstream_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
        let captured_request = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured_request);

        let upstream_task = tokio::spawn(async move {
            let (mut socket, _) = upstream_listener.accept().await.expect("accept upstream");
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 2048];
            loop {
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                let n = socket.read(&mut tmp).await.expect("read upstream req");
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
            }
            *captured_clone.lock().expect("lock captured") =
                String::from_utf8_lossy(&req_buf).into_owned();
            let body = b"{\"ok\":true}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.expect("write resp");
            socket.write_all(body).await.expect("write body");
            socket.shutdown().await.expect("shutdown upstream");
        });

        let mut allowed_stream = TcpStream::connect(proxy.addr())
            .await
            .expect("connect proxy for allowed request");
        let req = format!(
            "GET http://{upstream_addr}/v1/models HTTP/1.1\r\nHost: {upstream_addr}\r\nProxy-Authorization: leak-attempt\r\nConnection: close\r\n\r\n"
        );
        allowed_stream
            .write_all(req.as_bytes())
            .await
            .expect("write allowed request");
        let mut allowed_resp = Vec::new();
        allowed_stream
            .read_to_end(&mut allowed_resp)
            .await
            .expect("read allowed response");
        upstream_task.await.expect("upstream task finishes");

        let allowed_text = String::from_utf8_lossy(&allowed_resp);
        assert!(allowed_text.starts_with("HTTP/1.1 200 OK"));
        assert!(allowed_text.contains("{\"ok\":true}"));

        let upstream_seen = captured_request.lock().expect("lock captured").clone();
        assert!(
            upstream_seen.starts_with("GET /v1/models HTTP/1.1\r\n"),
            "expected rewritten origin-form request, got: {upstream_seen}"
        );
        assert!(
            upstream_seen.contains("Authorization: Bearer host-only-secret\r\n"),
            "missing injected host-scoped secret header: {upstream_seen}"
        );
        assert!(
            !upstream_seen.to_ascii_lowercase().contains("proxy-"),
            "proxy-* headers must be stripped: {upstream_seen}"
        );
        assert_eq!(proxy.allowed_count(), 1);
        assert_eq!(proxy.blocked_count(), 1);
    }
}
