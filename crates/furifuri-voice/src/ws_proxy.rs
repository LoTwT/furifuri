//! Proxy-aware TLS WebSocket transport (`ws://` / `wss://` over direct TCP, HTTP `CONNECT`,
//! or `SOCKS5h`) backed by `furifuri-net`'s explicit `rustls` (`ring` + native roots) config.
//!
//! Security and protocol invariants:
//! - Zero `aws-lc-sys`: reuses [`furifuri_net::shared_ws_tls_connector`] (`http/1.1` ALPN);
//! - API keys are passed strictly via HTTP upgrade headers (e.g. `x-goog-api-key`), never in
//!   query strings, and all diagnostic errors scrub secret values via [`furifuri_net::redact_secrets`];
//! - HTTP `CONNECT` response headers are read strictly up to `\r\n\r\n` so zero bytes of the
//!   subsequent TLS handshake or WebSocket stream are ever consumed prematurely;
//! - `https://` proxies explicitly return [`VoiceError::Unsupported`].

use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use furifuri_core::ProviderConfig;
use furifuri_net::{ProxyDecision, ProxySource, redact_secrets, resolve_proxy_decision_with_env};
use http::header::{HeaderName, HeaderValue};
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::VoiceError;

/// Re-exported WebSocket message type backed by `tokio-tungstenite` (`handshake`-only features).
pub type WsMessage = tokio_tungstenite::tungstenite::Message;

/// Maximum byte length permitted for an HTTP `CONNECT` proxy response header block.
const MAX_CONNECT_HEADER_BYTES: usize = 16 * 1024;

/// Transport stream carrying either plaintext TCP (`ws://`) or `rustls/ring` TLS (`wss://`).
#[derive(Debug)]
pub enum MaybeTlsStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Active proxy-aware WebSocket stream.
pub type ProxyWebSocketStream = WebSocketStream<MaybeTlsStream>;

/// Resolved proxy tunneling route for a target WebSocket endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsProxyRoute {
    Direct,
    HttpConnect(ParsedProxyEndpoint),
    Socks5h(ParsedProxyEndpoint),
}

/// Parsed proxy endpoint details (credentials are never formatted in `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedProxyEndpoint {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for ParsedProxyEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedProxyEndpoint")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("has_auth", &(self.username.is_some() || self.password.is_some()))
            .finish()
    }
}

/// Parsed WebSocket target host, port, and TLS flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsTarget {
    pub use_tls: bool,
    /// Bare hostname or bare IP literal (without surrounding `[` `]` for IPv6).
    pub bare_host: String,
    pub port: u16,
}

impl WsTarget {
    /// Parses a `ws://` or `wss://` URL into a [`WsTarget`].
    pub fn parse(ws_url: &str) -> Result<Self, VoiceError> {
        let parsed = Url::parse(ws_url).map_err(|err| {
            VoiceError::InvalidConfig(format!("invalid WebSocket URL: {err}"))
        })?;
        let use_tls = match parsed.scheme() {
            "wss" => true,
            "ws" => false,
            other => {
                return Err(VoiceError::InvalidConfig(format!(
                    "unsupported WebSocket URL scheme `{other}` (expected ws or wss)"
                )));
            }
        };
        let raw_host = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| VoiceError::InvalidConfig("WebSocket URL missing host".into()))?;
        let bare_host = strip_ipv6_brackets(raw_host).to_owned();
        let port = parsed
            .port_or_known_default()
            .unwrap_or(if use_tls { 443 } else { 80 });
        Ok(Self {
            use_tls,
            bare_host,
            port,
        })
    }

    /// Formats `host:port`, bracketing IPv6 literals as `[addr]:port` per RFC 3986 / RFC 9110.
    pub fn authority(&self) -> String {
        format_authority(&self.bare_host, self.port)
    }
}

/// Strips optional `[` and `]` around an IPv6 literal.
pub fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Formats `host:port`, adding brackets around bare IPv6 literals.
pub fn format_authority(bare_host: &str, port: u16) -> String {
    let bare = strip_ipv6_brackets(bare_host);
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

/// Evaluates standard `NO_PROXY` / `no_proxy` rules against `(bare_host, port)`.
pub fn matches_no_proxy(bare_host: &str, port: u16, no_proxy_raw: &str) -> bool {
    let host_lower = strip_ipv6_brackets(bare_host).trim().to_ascii_lowercase();
    if host_lower.is_empty() {
        return false;
    }

    for raw_entry in no_proxy_raw.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }

        let (pattern_host, pattern_port) = split_no_proxy_entry(entry);
        if let Some(expected_port) = pattern_port
            && expected_port != port
        {
            continue;
        }

        let pat = strip_ipv6_brackets(pattern_host).to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if let Some(suffix) = pat.strip_prefix('.') {
            if host_lower == suffix || host_lower.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if host_lower == pat || host_lower.ends_with(&format!(".{pat}")) {
            return true;
        }
    }

    false
}

fn split_no_proxy_entry(entry: &str) -> (&str, Option<u16>) {
    if let Some(rest) = entry.strip_prefix('[') {
        if let Some((addr, after)) = rest.split_once(']') {
            let port = after
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok());
            return (addr, port);
        }
        return (entry, None);
    }

    // Bare IPv6 address without brackets (e.g. `::1`): never split on `:`.
    if entry.matches(':').count() > 1 {
        return (entry, None);
    }

    if let Some((host, port_str)) = entry.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (host, Some(port));
    }

    (entry, None)
}

/// Parses a normalized proxy URL into a [`WsProxyRoute`], rejecting `https://` and other
/// unsupported schemes with [`VoiceError::Unsupported`].
pub fn parse_proxy_route(proxy_url: &str) -> Result<WsProxyRoute, VoiceError> {
    let parsed = Url::parse(proxy_url).map_err(|err| {
        VoiceError::InvalidConfig(format!("invalid proxy URL: {err}"))
    })?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "http" => {
            let endpoint = extract_proxy_endpoint(&parsed, 80)?;
            Ok(WsProxyRoute::HttpConnect(endpoint))
        }
        "socks5h" | "socks5" => {
            let endpoint = extract_proxy_endpoint(&parsed, 1080)?;
            Ok(WsProxyRoute::Socks5h(endpoint))
        }
        "https" => Err(VoiceError::Unsupported(
            "https:// proxy tunneling is not supported for WebSocket connections".into(),
        )),
        other => Err(VoiceError::Unsupported(format!(
            "unsupported proxy scheme `{other}://` for WebSocket connections"
        ))),
    }
}

fn extract_proxy_endpoint(parsed: &Url, default_port: u16) -> Result<ParsedProxyEndpoint, VoiceError> {
    let raw_host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| VoiceError::InvalidConfig("proxy URL missing host".into()))?;
    let host = strip_ipv6_brackets(raw_host).to_owned();
    let port = parsed.port().unwrap_or(default_port);

    let username = if !parsed.username().is_empty() {
        Some(percent_decode_str(parsed.username()))
    } else {
        None
    };
    let password = parsed.password().map(percent_decode_str);

    Ok(ParsedProxyEndpoint {
        host,
        port,
        username,
        password,
    })
}

fn percent_decode_str(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolves the WebSocket proxy route using [`furifuri_net::resolve_proxy_decision_with_env`]
/// plus `NO_PROXY`/`no_proxy` bypass evaluation for environment-sourced proxies.
pub fn resolve_ws_proxy_route_with_env<F>(
    config: &ProviderConfig,
    target: &WsTarget,
    env_lookup: F,
) -> Result<WsProxyRoute, VoiceError>
where
    F: Fn(&str) -> Option<String>,
{
    let decision = resolve_proxy_decision_with_env(config, &env_lookup);
    match decision {
        ProxyDecision::Direct | ProxyDecision::SystemOrDirect => Ok(WsProxyRoute::Direct),
        ProxyDecision::Explicit { url, source } => {
            if source == ProxySource::Env {
                for var in ["NO_PROXY", "no_proxy"] {
                    if let Some(no_proxy) = env_lookup(var)
                        && matches_no_proxy(&target.bare_host, target.port, &no_proxy)
                    {
                        return Ok(WsProxyRoute::Direct);
                    }
                }
            }
            parse_proxy_route(&url)
        }
    }
}

/// Resolves the WebSocket proxy route using the current process environment.
pub fn resolve_ws_proxy_route(
    config: &ProviderConfig,
    target: &WsTarget,
) -> Result<WsProxyRoute, VoiceError> {
    resolve_ws_proxy_route_with_env(config, target, |key| std::env::var(key).ok())
}

/// Opens a proxy-aware WebSocket connection (`ws://` or `wss://`) with explicit HTTP headers,
/// bounded by `connect_timeout` and `cancel`.
///
/// Any values in `secrets_to_redact` (e.g. `x-goog-api-key`) plus parsed proxy credentials are
/// scrubbed from all returned [`VoiceError`] diagnostics.
pub async fn connect_websocket(
    ws_url: &str,
    headers: &[(String, String)],
    provider_config: &ProviderConfig,
    connect_timeout: Duration,
    ws_config: Option<WebSocketConfig>,
    secrets_to_redact: &[&str],
    cancel: CancellationToken,
) -> Result<ProxyWebSocketStream, VoiceError> {
    let target = WsTarget::parse(ws_url).map_err(|err| err.redacted(secrets_to_redact))?;
    let route = resolve_ws_proxy_route(provider_config, &target)
        .map_err(|err| err.redacted(secrets_to_redact))?;

    let mut owned_secrets: Vec<String> = secrets_to_redact
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if let WsProxyRoute::HttpConnect(ep) | WsProxyRoute::Socks5h(ep) = &route {
        if let Some(u) = &ep.username {
            owned_secrets.push(u.clone());
        }
        if let Some(p) = &ep.password {
            owned_secrets.push(p.clone());
        }
    }
    let secret_refs: Vec<&str> = owned_secrets.iter().map(String::as_str).collect();

    let timeout_ms = connect_timeout.as_millis().min(u64::MAX as u128) as u64;
    let connect_fut = connect_websocket_inner(ws_url, &target, &route, headers, ws_config);

    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(VoiceError::Cancelled),
        timed = tokio::time::timeout(connect_timeout, connect_fut) => {
            match timed {
                Ok(res) => res,
                Err(_) => Err(VoiceError::StartupTimeout { timeout_ms }),
            }
        }
    };

    result.map_err(|err| err.redacted(&secret_refs))
}

async fn connect_websocket_inner(
    ws_url: &str,
    target: &WsTarget,
    route: &WsProxyRoute,
    headers: &[(String, String)],
    ws_config: Option<WebSocketConfig>,
) -> Result<ProxyWebSocketStream, VoiceError> {
    let tcp = establish_tcp_tunnel(target, route).await?;
    let _ = tcp.set_nodelay(true);

    let stream = if target.use_tls {
        let connector = furifuri_net::shared_ws_tls_connector()?;
        let server_name = ServerName::try_from(target.bare_host.clone()).map_err(|_| {
            VoiceError::InvalidConfig(format!(
                "invalid TLS server name `{}`",
                target.bare_host
            ))
        })?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|err| VoiceError::NetworkError(format!("TLS handshake failed: {err}")))?;
        MaybeTlsStream::Tls(Box::new(tls))
    } else {
        MaybeTlsStream::Plain(tcp)
    };

    let mut request = ws_url.into_client_request().map_err(|err| {
        VoiceError::InvalidConfig(format!("failed to build WebSocket request: {err}"))
    })?;
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
            VoiceError::InvalidConfig(format!("invalid WebSocket header name `{name}`: {err}"))
        })?;
        let header_val = HeaderValue::from_str(value).map_err(|err| {
            VoiceError::InvalidConfig(format!("invalid WebSocket header value for `{name}`: {err}"))
        })?;
        request.headers_mut().insert(header_name, header_val);
    }

    let (ws_stream, _response) = client_async_with_config(request, stream, ws_config)
        .await
        .map_err(map_ws_handshake_error)?;

    Ok(ws_stream)
}

async fn establish_tcp_tunnel(
    target: &WsTarget,
    route: &WsProxyRoute,
) -> Result<TcpStream, VoiceError> {
    match route {
        WsProxyRoute::Direct => TcpStream::connect((target.bare_host.as_str(), target.port))
            .await
            .map_err(|err| {
                VoiceError::NetworkError(format!(
                    "TCP connect to {} failed: {err}",
                    target.authority()
                ))
            }),
        WsProxyRoute::HttpConnect(proxy) => {
            let mut tcp = TcpStream::connect((proxy.host.as_str(), proxy.port))
                .await
                .map_err(|err| {
                    VoiceError::NetworkError(format!(
                        "TCP connect to HTTP proxy {} failed: {err}",
                        format_authority(&proxy.host, proxy.port)
                    ))
                })?;
            perform_http_connect(&mut tcp, target, proxy).await?;
            Ok(tcp)
        }
        WsProxyRoute::Socks5h(proxy) => {
            let mut tcp = TcpStream::connect((proxy.host.as_str(), proxy.port))
                .await
                .map_err(|err| {
                    VoiceError::NetworkError(format!(
                        "TCP connect to SOCKS5h proxy {} failed: {err}",
                        format_authority(&proxy.host, proxy.port)
                    ))
                })?;
            perform_socks5h_connect(&mut tcp, target, proxy).await?;
            Ok(tcp)
        }
    }
}

/// Performs an HTTP `CONNECT` tunnel handshake on `stream`, reading strictly up to the
/// `\r\n\r\n` header terminator so zero post-header TLS/WebSocket bytes are ever consumed.
pub async fn perform_http_connect<S>(
    stream: &mut S,
    target: &WsTarget,
    proxy: &ParsedProxyEndpoint,
) -> Result<(), VoiceError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let authority = target.authority();
    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );

    if proxy.username.is_some() || proxy.password.is_some() {
        let user = proxy.username.as_deref().unwrap_or("");
        let pass = proxy.password.as_deref().unwrap_or("");
        let creds = format!("{user}:{pass}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|err| VoiceError::NetworkError(format!("HTTP CONNECT write failed: {err}")))?;
    stream
        .flush()
        .await
        .map_err(|err| VoiceError::NetworkError(format!("HTTP CONNECT flush failed: {err}")))?;

    // Read one byte at a time until `\r\n\r\n` so we NEVER over-read subsequent TLS/WS bytes.
    let mut header_bytes = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.map_err(|err| {
            VoiceError::NetworkError(format!("HTTP CONNECT response read failed: {err}"))
        })?;
        if n == 0 {
            return Err(VoiceError::NetworkError(
                "HTTP CONNECT proxy closed connection before completing response headers".into(),
            ));
        }
        header_bytes.push(byte[0]);
        if header_bytes.ends_with(b"\r\n\r\n") {
            break;
        }
        if header_bytes.len() > MAX_CONNECT_HEADER_BYTES {
            return Err(VoiceError::NetworkError(
                "HTTP CONNECT proxy response headers exceeded 16 KiB limit".into(),
            ));
        }
    }

    let header_text = String::from_utf8_lossy(&header_bytes);
    let status_line = header_text
        .split("\r\n")
        .next()
        .unwrap_or("")
        .trim();
    let mut parts = status_line.split_whitespace();
    let http_ver = parts.next().unwrap_or("");
    let status_code = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            VoiceError::NetworkError(format!(
                "malformed HTTP CONNECT status line: `{status_line}`"
            ))
        })?;
    if !http_ver.starts_with("HTTP/1.") {
        return Err(VoiceError::NetworkError(format!(
            "unexpected HTTP CONNECT protocol version `{http_ver}`"
        )));
    }

    match status_code {
        200..=299 => Ok(()),
        407 => Err(VoiceError::AuthError(format!(
            "HTTP proxy authentication required (407): {status_line}"
        ))),
        _ => Err(VoiceError::NetworkError(format!(
            "HTTP CONNECT proxy rejected tunnel with status {status_code}: {status_line}"
        ))),
    }
}

/// Performs a `SOCKS5h` (remote DNS / IPv4 / IPv6) tunnel handshake on `stream`.
pub async fn perform_socks5h_connect<S>(
    stream: &mut S,
    target: &WsTarget,
    proxy: &ParsedProxyEndpoint,
) -> Result<(), VoiceError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let has_auth = proxy.username.is_some() || proxy.password.is_some();
    if has_auth {
        stream
            .write_all(&[0x05, 0x02, 0x00, 0x02])
            .await
            .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 greeting write failed: {err}")))?;
    } else {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 greeting write failed: {err}")))?;
    }
    stream
        .flush()
        .await
        .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 greeting flush failed: {err}")))?;

    let mut method_reply = [0u8; 2];
    stream
        .read_exact(&mut method_reply)
        .await
        .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 greeting read failed: {err}")))?;
    if method_reply[0] != 0x05 {
        return Err(VoiceError::NetworkError(format!(
            "unexpected SOCKS version 0x{:02x}",
            method_reply[0]
        )));
    }

    match method_reply[1] {
        0x00 => {}
        0x02 => {
            if !has_auth {
                return Err(VoiceError::AuthError(
                    "SOCKS5 proxy requested username/password authentication but none was configured"
                        .into(),
                ));
            }
            let user = proxy.username.as_deref().unwrap_or("").as_bytes();
            let pass = proxy.password.as_deref().unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(VoiceError::InvalidConfig(
                    "SOCKS5 credentials exceed 255-byte protocol limit".into(),
                ));
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user);
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass);
            stream.write_all(&auth_req).await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 auth write failed: {err}"))
            })?;
            stream.flush().await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 auth flush failed: {err}"))
            })?;

            let mut auth_reply = [0u8; 2];
            stream.read_exact(&mut auth_reply).await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 auth read failed: {err}"))
            })?;
            if auth_reply[1] != 0x00 {
                return Err(VoiceError::AuthError(format!(
                    "SOCKS5 proxy authentication failed (status 0x{:02x})",
                    auth_reply[1]
                )));
            }
        }
        0xFF => {
            return Err(VoiceError::AuthError(
                "SOCKS5 proxy rejected all offered authentication methods".into(),
            ));
        }
        other => {
            return Err(VoiceError::NetworkError(format!(
                "SOCKS5 proxy selected unsupported auth method 0x{other:02x}"
            )));
        }
    }

    // Build SOCKS5 CONNECT request (ATYP=0x03 domain name guarantees remote DNS resolution).
    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = target.bare_host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let domain = target.bare_host.as_bytes();
        if domain.is_empty() || domain.len() > 255 {
            return Err(VoiceError::InvalidConfig(format!(
                "invalid SOCKS5h domain length ({} bytes)",
                domain.len()
            )));
        }
        req.push(0x03);
        req.push(domain.len() as u8);
        req.extend_from_slice(domain);
    }
    req.extend_from_slice(&target.port.to_be_bytes());

    stream
        .write_all(&req)
        .await
        .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 CONNECT write failed: {err}")))?;
    stream
        .flush()
        .await
        .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 CONNECT flush failed: {err}")))?;

    let mut reply_hdr = [0u8; 4];
    stream
        .read_exact(&mut reply_hdr)
        .await
        .map_err(|err| VoiceError::NetworkError(format!("SOCKS5 CONNECT reply read failed: {err}")))?;
    if reply_hdr[0] != 0x05 {
        return Err(VoiceError::NetworkError(format!(
            "unexpected SOCKS5 reply version 0x{:02x}",
            reply_hdr[0]
        )));
    }
    if reply_hdr[1] != 0x00 {
        return Err(VoiceError::NetworkError(format!(
            "SOCKS5h proxy failed to connect to {} (reply code 0x{:02x})",
            target.authority(),
            reply_hdr[1]
        )));
    }

    // Drain exact bound address + port bytes without over-reading subsequent TLS/WS data.
    match reply_hdr[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            stream.read_exact(&mut rest).await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 IPv4 bind tail read failed: {err}"))
            })?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            stream.read_exact(&mut rest).await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 IPv6 bind tail read failed: {err}"))
            })?;
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            stream.read_exact(&mut len_buf).await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 domain bind len read failed: {err}"))
            })?;
            let mut rest = vec![0u8; usize::from(len_buf[0]) + 2];
            stream.read_exact(&mut rest).await.map_err(|err| {
                VoiceError::NetworkError(format!("SOCKS5 domain bind tail read failed: {err}"))
            })?;
        }
        other => {
            return Err(VoiceError::NetworkError(format!(
                "SOCKS5 reply contained unknown address type 0x{other:02x}"
            )));
        }
    }

    Ok(())
}

fn map_ws_handshake_error(err: tokio_tungstenite::tungstenite::Error) -> VoiceError {
    use tokio_tungstenite::tungstenite::Error as WsErr;
    match err {
        WsErr::Http(resp) => {
            let status = resp.status().as_u16();
            let retry_after_ms = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after_header_ms);
            match status {
                401 | 403 => VoiceError::AuthError(format!(
                    "WebSocket upgrade rejected with HTTP {status}"
                )),
                408 | 429 | 500 | 502 | 503 | 504 => VoiceError::Retryable {
                    message: format!("WebSocket upgrade failed with HTTP {status}"),
                    retry_after_ms,
                },
                _ => VoiceError::NetworkError(format!(
                    "WebSocket upgrade failed with HTTP {status}"
                )),
            }
        }
        WsErr::Url(u) => VoiceError::InvalidConfig(format!("WebSocket URL error: {u}")),
        other => VoiceError::NetworkError(format!("WebSocket handshake failed: {other}")),
    }
}

fn parse_retry_after_header_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.saturating_mul(1_000));
    }
    if let Ok(secs_f) = trimmed.parse::<f64>()
        && secs_f.is_finite()
        && secs_f >= 0.0
    {
        return Some((secs_f * 1_000.0).round() as u64);
    }
    None
}

/// Redacts sensitive substrings from any diagnostic message (re-exported convenience wrapper).
pub fn redact_ws_diagnostic(msg: &str, secrets: &[&str]) -> String {
    redact_secrets(msg, secrets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn ws_transport_deps_link_without_global_crypto_provider() {
        let msg = WsMessage::Ping(Vec::new().into());
        assert!(msg.is_ping());
        let _connector =
            furifuri_net::shared_ws_tls_connector().expect("shared ws tls connector should build");
    }

    #[test]
    fn target_parsing_ipv6_authority_and_no_proxy_rules() {
        let v6 = WsTarget::parse("wss://[::1]:8443/ws/test").unwrap();
        assert!(v6.use_tls);
        assert_eq!(v6.bare_host, "::1");
        assert_eq!(v6.port, 8443);
        assert_eq!(v6.authority(), "[::1]:8443");

        let domain = WsTarget::parse("wss://generativelanguage.googleapis.com/ws/bidi").unwrap();
        assert_eq!(domain.bare_host, "generativelanguage.googleapis.com");
        assert_eq!(domain.port, 443);
        assert_eq!(domain.authority(), "generativelanguage.googleapis.com:443");

        assert!(matches_no_proxy("localhost", 8080, "localhost,127.0.0.1"));
        assert!(matches_no_proxy("api.internal.local", 443, ".internal.local"));
        assert!(matches_no_proxy("internal.local", 443, ".internal.local"));
        assert!(matches_no_proxy("::1", 8443, "[::1]:8443"));
        assert!(!matches_no_proxy("::1", 9000, "[::1]:8443"));
        assert!(matches_no_proxy("anything.com", 443, "*"));
        assert!(!matches_no_proxy(
            "generativelanguage.googleapis.com",
            443,
            "localhost,127.0.0.1,.corp"
        ));
    }

    #[test]
    fn https_proxy_returns_unsupported_and_env_no_proxy_bypasses() {
        let cfg = ProviderConfig {
            force_direct: false,
            proxy_url: Some("https://secure-proxy.local:8443".into()),
            ..ProviderConfig::default()
        };
        let target = WsTarget::parse("wss://generativelanguage.googleapis.com/ws").unwrap();
        let err = resolve_ws_proxy_route_with_env(&cfg, &target, |_| None)
            .expect_err("https proxy must be unsupported");
        assert!(matches!(err, VoiceError::Unsupported(_)));

        let env_cfg = ProviderConfig::default();
        let local_target = WsTarget::parse("ws://127.0.0.1:9999/ws").unwrap();
        let bypassed = resolve_ws_proxy_route_with_env(&env_cfg, &local_target, |k| match k {
            "HTTPS_PROXY" => Some("http://proxy.local:8080".into()),
            "NO_PROXY" => Some("127.0.0.1,localhost".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(bypassed, WsProxyRoute::Direct);

        let proxied = resolve_ws_proxy_route_with_env(&env_cfg, &target, |k| match k {
            "ALL_PROXY" => Some("socks5://user:pass@127.0.0.1:1080".into()),
            "NO_PROXY" => Some("127.0.0.1,localhost".into()),
            _ => None,
        })
        .unwrap();
        assert!(matches!(proxied, WsProxyRoute::Socks5h(_)));
    }

    #[tokio::test]
    async fn http_connect_preserves_post_header_bytes_and_handles_auth_and_407() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req_buf.push(b[0]);
            }
            let req_str = String::from_utf8_lossy(&req_buf).into_owned();
            assert!(req_str.starts_with("CONNECT [::1]:443 HTTP/1.1\r\n"));
            assert!(req_str.contains("Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));

            // Send HTTP 200 header immediately coalesced with simulated TLS ServerHello bytes.
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: test\r\n\r\nTLS_BYTES_INTACT")
                .await
                .unwrap();
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let target = WsTarget::parse("wss://[::1]:443/ws").unwrap();
        let proxy = ParsedProxyEndpoint {
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("user".into()),
            password: Some("secret".into()),
        };
        perform_http_connect(&mut client, &target, &proxy)
            .await
            .expect("HTTP CONNECT should succeed");

        let mut tail = [0u8; 16];
        client.read_exact(&mut tail).await.unwrap();
        assert_eq!(&tail, b"TLS_BYTES_INTACT");
        server.await.unwrap();

        // Now verify HTTP 407 maps to VoiceError::AuthError.
        let listener_407 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_407 = listener_407.local_addr().unwrap();
        let server_407 = tokio::spawn(async move {
            let (mut sock, _) = listener_407.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req_buf.push(b[0]);
            }
            sock.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });

        let mut client_407 = TcpStream::connect(addr_407).await.unwrap();
        let err = perform_http_connect(&mut client_407, &target, &proxy)
            .await
            .expect_err("407 must return AuthError");
        assert!(matches!(err, VoiceError::AuthError(_)));
        server_407.await.unwrap();
    }

    #[tokio::test]
    async fn socks5h_sends_domain_atyp_03_and_preserves_subsequent_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Greeting: ver=5, nmethods=2, methods=[0x00, 0x02]
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            // Select username/password auth (0x02)
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            // Read RFC 1929 auth
            let mut auth_hdr = [0u8; 2];
            sock.read_exact(&mut auth_hdr).await.unwrap();
            assert_eq!(auth_hdr[0], 0x01);
            let mut user = vec![0u8; auth_hdr[1] as usize];
            sock.read_exact(&mut user).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut pass = vec![0u8; plen[0] as usize];
            sock.read_exact(&mut pass).await.unwrap();
            assert_eq!(user, b"alice");
            assert_eq!(pass, b"p@ss");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            // Read CONNECT request with ATYP=0x03 remote domain name
            let mut hdr = [0u8; 4];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr, [0x05, 0x01, 0x00, 0x03]);
            let mut dlen = [0u8; 1];
            sock.read_exact(&mut dlen).await.unwrap();
            let mut domain = vec![0u8; dlen[0] as usize];
            sock.read_exact(&mut domain).await.unwrap();
            let mut port = [0u8; 2];
            sock.read_exact(&mut port).await.unwrap();
            assert_eq!(domain, b"generativelanguage.googleapis.com");
            assert_eq!(u16::from_be_bytes(port), 443);

            // Reply success + coalesced TLS payload
            let mut reply = vec![0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x1F, 0x90];
            reply.extend_from_slice(b"SOCKS_NEXT_FRAME");
            sock.write_all(&reply).await.unwrap();
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let target = WsTarget::parse("wss://generativelanguage.googleapis.com/ws/bidi").unwrap();
        let proxy = ParsedProxyEndpoint {
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("alice".into()),
            password: Some("p@ss".into()),
        };
        perform_socks5h_connect(&mut client, &target, &proxy)
            .await
            .expect("SOCKS5h connect should succeed");

        let mut tail = [0u8; 16];
        client.read_exact(&mut tail).await.unwrap();
        assert_eq!(&tail, b"SOCKS_NEXT_FRAME");
        server.await.unwrap();
    }
}
