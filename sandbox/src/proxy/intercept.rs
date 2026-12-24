//! The intercepting web proxy of the engagement's target connections (Stage 19, #22).
//!
//! For an **in-scope** HTTPS target the host proxy does not blind-tunnel the `CONNECT`: it
//! terminates TLS with a per-host leaf certificate signed by a CA it generates once, reads the
//! plaintext HTTP request and response, records each as an [`HttpExchange`], and re-originates TLS
//! to the real target (verifying the target's own certificate against the host's trust store). In-
//! scope plain HTTP is captured the same way, without any TLS. Out-of-scope and unlisted traffic is
//! never intercepted — it tunnels end-to-end as before, so no certificate of ours is ever presented
//! for a host we were not told to touch.
//!
//! Security (reviewed): the CA **private key never leaves the host**. Only the CA's public
//! certificate is written where the sandbox can read it (so in-sandbox curl/python trust the
//! intercepted TLS); the key stays in this process's memory, in [`Ca`], and is written nowhere.
//! Leaf keys are generated on the host too and never leave it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use breacher_contracts::{ExchangeId, HttpExchange, Timestamp};

/// The most bytes of one request or response body kept (and relayed through interception). A body
/// larger than this ends the intercepted connection rather than being partly captured.
const MAX_BODY: usize = 16 * 1024 * 1024;
/// The most header bytes read before giving up.
const MAX_HEAD: usize = 64 * 1024;
/// The most exchanges kept in the capture store; the oldest are dropped past this.
const MAX_EXCHANGES: usize = 1024;
/// Where the host looks for the system CA bundle, to verify the real target's certificate when
/// re-originating TLS.
const ROOT_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// The intercepting proxy: the CA, the per-host leaf cache, the upstream trust store, and the
/// captured exchanges.
pub(crate) struct Intercept {
    ca: Ca,
    /// Per-host rustls server configs (leaf + chain), made on first use.
    leaves: Mutex<HashMap<String, Arc<ServerConfig>>>,
    /// Trust store for verifying the real target when re-originating TLS.
    upstream: Arc<ClientConfig>,
    store: Mutex<Store>,
    next_id: AtomicU64,
}

/// The captured exchanges, newest last, capped.
#[derive(Default)]
struct Store {
    exchanges: Vec<HttpExchange>,
}

/// A locally generated certificate authority. Its private key stays here, on the host, and is
/// written nowhere.
struct Ca {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
    pem: String,
}

/// An outbound request to replay through the intercepting proxy.
pub(crate) struct Outbound<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub path: &'a str,
    pub tls: bool,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub addr: std::net::SocketAddr,
}

/// The bytes moved and what was seen, for the proxy's log line.
pub(crate) struct Served {
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub method: String,
    pub url: String,
}

impl Intercept {
    /// Generates the CA and builds the upstream trust store. Fails only if the crypto backend or
    /// the CA generation does.
    pub(crate) fn new() -> Result<Self, String> {
        let ca = Ca::new()?;
        let upstream = Arc::new(upstream_config()?);
        Ok(Self {
            ca,
            leaves: Mutex::new(HashMap::new()),
            upstream,
            store: Mutex::new(Store::default()),
            next_id: AtomicU64::new(1),
        })
    }

    /// The CA's public certificate, PEM, for injection into the sandbox trust store. The private
    /// key is never exposed.
    pub(crate) fn ca_pem(&self) -> &str {
        &self.ca.pem
    }

    /// The captured exchanges, newest last.
    pub(crate) fn captured(&self) -> Vec<HttpExchange> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner).exchanges.clone()
    }

    fn push(&self, exchange: HttpExchange) {
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        store.exchanges.push(exchange);
        let len = store.exchanges.len();
        if len > MAX_EXCHANGES {
            store.exchanges.drain(..len - MAX_EXCHANGES);
        }
    }

    fn new_id(&self) -> ExchangeId {
        ExchangeId::new(format!("x{}", self.next_id.fetch_add(1, Ordering::Relaxed)))
    }

    /// The rustls server config for `host`, made and cached on first use.
    fn leaf(&self, host: &str) -> Result<Arc<ServerConfig>, String> {
        if let Some(config) = self.leaves.lock().unwrap_or_else(PoisonError::into_inner).get(host) {
            return Ok(Arc::clone(config));
        }
        let config = Arc::new(self.ca.server_config(host)?);
        self.leaves.lock().unwrap_or_else(PoisonError::into_inner).insert(host.to_string(), Arc::clone(&config));
        Ok(config)
    }

    /// Intercepts one HTTPS exchange: terminates TLS to the client (replaying the `hello` bytes the
    /// proxy already read), re-originates TLS to `upstream` (the target, already connected and
    /// verified against the trust store), captures the request and response, and relays them. One
    /// request/response per connection, `Connection: close`, as the plain-HTTP path does.
    pub(crate) async fn tls<C>(
        &self,
        client: C,
        upstream: TcpStream,
        host: &str,
        port: u16,
        hello: Vec<u8>,
    ) -> Result<Served, String>
    where
        C: AsyncRead + AsyncWrite + Unpin,
    {
        let server_config = self.leaf(host)?;
        let acceptor = TlsAcceptor::from(server_config);
        let client = acceptor
            .accept(Prepend::new(hello, client))
            .await
            .map_err(|err| format!("TLS to the client failed: {err}"))?;
        let name = ServerName::try_from(host.to_string()).map_err(|_| format!("`{host}` isn't a TLS server name"))?;
        let connector = TlsConnector::from(Arc::clone(&self.upstream));
        let upstream =
            connector.connect(name, upstream).await.map_err(|err| format!("TLS to the target failed: {err}"))?;
        self.exchange(client, upstream, host, port, true, None).await
    }

    /// Intercepts one plain-HTTP exchange over the already-open `client`/`upstream` byte streams.
    /// `origin` is the origin-form request target (`/path?query`) the proxy parsed, so the request
    /// that goes upstream is origin-form even though the client sent absolute-form to the proxy.
    pub(crate) async fn plain<C>(
        &self,
        client: Prepend<C>,
        upstream: TcpStream,
        host: &str,
        port: u16,
        origin: &str,
    ) -> Result<Served, String>
    where
        C: AsyncRead + AsyncWrite + Unpin,
    {
        self.exchange(client, upstream, host, port, false, Some(origin)).await
    }

    /// The shared body of interception, over any already-established streams: read the request,
    /// send it on, read the response, capture, relay. `tls` only affects the recorded URL scheme;
    /// `origin`, when given, replaces the request line's target (plain HTTP's absolute-form). A
    /// target that doesn't answer with HTTP is relayed raw and not captured, so a non-HTTP service
    /// on an in-scope port still works.
    async fn exchange<A, B>(
        &self,
        mut client: A,
        mut upstream: B,
        host: &str,
        port: u16,
        tls: bool,
        origin: Option<&str>,
    ) -> Result<Served, String>
    where
        A: AsyncRead + AsyncWrite + Unpin,
        B: AsyncRead + AsyncWrite + Unpin,
    {
        let request = Message::read(&mut client, true).await?;
        let (method, request_target) = request.request_line()?;
        let target = origin.unwrap_or(&request_target).to_string();
        let scheme = if tls { "https" } else { "http" };
        let authority =
            if (tls && port == 443) || (!tls && port == 80) { host.to_string() } else { format!("{host}:{port}") };
        let url = format!("{scheme}://{authority}{target}");

        let to_upstream = rebuild(&method, &target, Some(&authority), &request.headers, &request.body);
        upstream.write_all(&to_upstream).await.map_err(|err| format!("sending to the target failed: {err}"))?;
        upstream.flush().await.ok();

        let response = match Message::read_or_raw(&mut upstream).await {
            Ok(response) => response,
            Err(raw) => {
                // Not HTTP: relay the raw bytes and don't capture it.
                client.write_all(&raw).await.map_err(|err| format!("relaying to the client failed: {err}"))?;
                client.flush().await.ok();
                return Ok(Served { bytes_up: to_upstream.len() as u64, bytes_down: raw.len() as u64, method, url });
            }
        };
        let status = response.status()?;
        let to_client = rebuild_response(status, &response.reason, &response.headers, &response.body);
        client.write_all(&to_client).await.map_err(|err| format!("sending to the client failed: {err}"))?;
        client.flush().await.ok();

        let at = now();
        let exchange = HttpExchange {
            id: self.new_id(),
            method: method.clone(),
            url: url.clone(),
            request_headers: request.headers,
            request_body: request.body,
            status,
            response_headers: response.headers,
            response_body: response.body,
            at,
        };
        let served = Served { bytes_up: to_upstream.len() as u64, bytes_down: to_client.len() as u64, method, url };
        self.push(exchange);
        Ok(served)
    }

    /// Re-sends a request to an in-scope target (already scope-checked by the proxy), captures the
    /// resulting exchange, and returns it.
    pub(crate) async fn replay(&self, out: Outbound<'_>) -> Result<HttpExchange, String> {
        let Outbound { method, host, port, path, tls, headers, body, addr } = out;
        let stream = TcpStream::connect(addr).await.map_err(|err| format!("couldn't connect to {host}: {err}"))?;
        let scheme = if tls { "https" } else { "http" };
        let authority =
            if (tls && port == 443) || (!tls && port == 80) { host.to_string() } else { format!("{host}:{port}") };
        let url = format!("{scheme}://{authority}{path}");
        let to_upstream = rebuild(method, path, Some(&authority), headers, body);
        let response = if tls {
            let name = ServerName::try_from(host.to_string()).map_err(|_| format!("`{host}` isn't a TLS name"))?;
            let connector = TlsConnector::from(Arc::clone(&self.upstream));
            let mut up =
                connector.connect(name, stream).await.map_err(|err| format!("TLS to the target failed: {err}"))?;
            up.write_all(&to_upstream).await.map_err(|err| format!("sending failed: {err}"))?;
            up.flush().await.ok();
            Message::read(&mut up, false).await?
        } else {
            let mut up = stream;
            up.write_all(&to_upstream).await.map_err(|err| format!("sending failed: {err}"))?;
            up.flush().await.ok();
            Message::read(&mut up, false).await?
        };
        let status = response.status()?;
        let exchange = HttpExchange {
            id: self.new_id(),
            method: method.to_string(),
            url,
            request_headers: headers.to_vec(),
            request_body: body.to_vec(),
            status,
            response_headers: response.headers,
            response_body: response.body,
            at: now(),
        };
        self.push(exchange.clone());
        Ok(exchange)
    }
}

impl Ca {
    fn new() -> Result<Self, String> {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyUsagePurpose};
        let key = rcgen::KeyPair::generate().map_err(|err| format!("couldn't generate the CA key: {err}"))?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|err| format!("CA params: {err}"))?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.distinguished_name.push(DnType::CommonName, "Breacher Intercept CA");
        params.distinguished_name.push(DnType::OrganizationName, "Breacher");
        let cert = params.self_signed(&key).map_err(|err| format!("couldn't make the CA certificate: {err}"))?;
        let pem = cert.pem();
        Ok(Self { cert, key, pem })
    }

    /// A rustls server config presenting a fresh leaf for `host`, signed by this CA.
    fn server_config(&self, host: &str) -> Result<ServerConfig, String> {
        use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyUsagePurpose};
        let leaf_key = rcgen::KeyPair::generate().map_err(|err| format!("couldn't generate a leaf key: {err}"))?;
        let mut params =
            CertificateParams::new(vec![host.to_string()]).map_err(|err| format!("leaf params for {host}: {err}"))?;
        params.distinguished_name.push(DnType::CommonName, host);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = params
            .signed_by(&leaf_key, &self.cert, &self.key)
            .map_err(|err| format!("couldn't sign a leaf for {host}: {err}"))?;
        let chain: Vec<CertificateDer<'static>> = vec![leaf.der().clone(), self.cert.der().clone()];
        let key = PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into();
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|err| format!("TLS versions: {err}"))?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|err| format!("server config for {host}: {err}"))
    }
}

/// The upstream trust store and client config: the system roots, so the real target's certificate
/// is verified when re-originating TLS (a MITM proxy that didn't verify upstream would be a hole).
fn upstream_config() -> Result<ClientConfig, String> {
    let mut roots = RootCertStore::empty();
    let mut loaded = 0usize;
    for path in ROOT_BUNDLES {
        let Ok(pem) = std::fs::read(path) else { continue };
        let mut reader = std::io::BufReader::new(pem.as_slice());
        for cert in rustls_pemfile::certs(&mut reader).flatten() {
            if roots.add(cert).is_ok() {
                loaded += 1;
            }
        }
        if loaded > 0 {
            break;
        }
    }
    if loaded == 0 {
        return Err("no system CA bundle found to verify intercepted targets".into());
    }
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("TLS versions: {err}"))?
        .with_root_certificates(roots)
        .with_no_client_auth()
        .pipe(Ok)
}

/// Current wall-clock as a [`Timestamp`] (ms since the epoch).
fn now() -> Timestamp {
    Timestamp(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64))
}

/// A parsed HTTP message: the first line split into parts, the headers, and the full body.
struct Message {
    first: String,
    headers: Vec<(String, String)>,
    reason: String,
    body: Vec<u8>,
}

impl Message {
    /// Reads a whole HTTP message (head and body) from `stream`. `is_request` only affects how an
    /// unframed body is treated: a request without a declared body has none, while a response
    /// without one is read until the stream ends.
    async fn read<S: AsyncRead + Unpin>(stream: &mut S, is_request: bool) -> Result<Self, String> {
        let mut buf = Vec::new();
        let head_end = loop {
            if let Some(at) = find_crlf2(&buf) {
                break at;
            }
            if buf.len() > MAX_HEAD {
                return Err("the HTTP head is too large".into());
            }
            let mut chunk = [0u8; 16 * 1024];
            let n = stream.read(&mut chunk).await.map_err(|err| format!("reading the head failed: {err}"))?;
            if n == 0 {
                return Err("the connection ended before a complete HTTP head".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        Self::parse(stream, buf, head_end, is_request).await
    }

    /// Reads a response, or — when the target doesn't speak HTTP — returns the raw bytes seen so the
    /// caller can relay them verbatim. Anything that isn't `HTTP/...` is treated as not HTTP.
    async fn read_or_raw<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Self, Vec<u8>> {
        let mut buf = Vec::new();
        loop {
            if let Some(end) = find_crlf2(&buf) {
                let salvage = buf.clone();
                return match Self::parse(stream, buf, end, false).await {
                    Ok(message) => Ok(message),
                    Err(_) => {
                        let mut raw = salvage;
                        let _ = stream.read_to_end(&mut raw).await;
                        Err(raw)
                    }
                };
            }
            if (buf.len() >= 5 && !buf.starts_with(b"HTTP/")) || buf.len() > MAX_HEAD {
                let _ = stream.read_to_end(&mut buf).await;
                return Err(buf);
            }
            let mut chunk = [0u8; 16 * 1024];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return Err(buf),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// Parses the head already found in `buf` (ending at `head_end`) and reads the body. On a body
    /// error the error carries the bytes seen so far as a UTF-8-lossy string, for salvage.
    async fn parse<S: AsyncRead + Unpin>(
        stream: &mut S,
        mut buf: Vec<u8>,
        head_end: usize,
        is_request: bool,
    ) -> Result<Self, String> {
        let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| "the HTTP head isn't text".to_string())?;
        let mut lines = head.split("\r\n");
        let first = lines.next().unwrap_or_default().to_string();
        let reason = first.splitn(3, ' ').nth(2).unwrap_or_default().to_string();
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (name, value) = line.split_once(':').ok_or_else(|| "a malformed header".to_string())?;
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
        let mut body = buf.split_off(head_end + 4);
        read_body(stream, &headers, &mut body, is_request).await?;
        Ok(Self { first, headers, reason, body })
    }

    /// The method and request target of a request's first line.
    fn request_line(&self) -> Result<(String, String), String> {
        let mut parts = self.first.split(' ');
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return Err("a malformed request line".into());
        };
        Ok((method.to_string(), target.to_string()))
    }

    /// The status code of a response's first line.
    fn status(&self) -> Result<u16, String> {
        self.first.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| "a malformed status line".into())
    }
}

/// Reads the body that follows the head already in `body`, by the headers' framing: `Content-Length`,
/// `chunked` (decoded into plain bytes), else none for a request and read-to-end for a response.
async fn read_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    headers: &[(String, String)],
    body: &mut Vec<u8>,
    is_request: bool,
) -> Result<(), String> {
    let get = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    if get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        return read_chunked(stream, body).await;
    }
    if let Some(len) = get("content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
        if len > MAX_BODY {
            return Err("the body is too large to intercept".into());
        }
        while body.len() < len {
            let mut chunk = [0u8; 16 * 1024];
            let n = stream.read(&mut chunk).await.map_err(|err| format!("reading the body failed: {err}"))?;
            if n == 0 {
                return Err("the body ended early".into());
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(len);
        return Ok(());
    }
    if is_request {
        // No framing on a request means no body.
        return Ok(());
    }
    // A response with neither: read to end.
    loop {
        if body.len() > MAX_BODY {
            return Err("the body is too large to intercept".into());
        }
        let mut chunk = [0u8; 16 * 1024];
        let n = stream.read(&mut chunk).await.map_err(|err| format!("reading the body failed: {err}"))?;
        if n == 0 {
            return Ok(());
        }
        body.extend_from_slice(&chunk[..n]);
    }
}

/// Reads a chunked body into `body`, decoded into plain bytes (the `body` buffer starts holding
/// whatever was already read past the head).
async fn read_chunked<S: AsyncRead + Unpin>(stream: &mut S, body: &mut Vec<u8>) -> Result<(), String> {
    let mut raw = std::mem::take(body);
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        let line_end = loop {
            if let Some(rel) = raw[at..].windows(2).position(|w| w == b"\r\n") {
                break at + rel;
            }
            if raw.len() - at > 64 {
                return Err("a bad chunk size".into());
            }
            fill(stream, &mut raw).await?;
        };
        let size_text = std::str::from_utf8(&raw[at..line_end]).unwrap_or("").split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| "a bad chunk size".to_string())?;
        // Reject an oversize chunk before any arithmetic, so a huge declared size can't wrap the
        // `out.len() + size` / `at + size + 2` checks below and panic on the slice.
        if size > MAX_BODY {
            return Err("the body is too large to intercept".into());
        }
        at = line_end + 2;
        if size == 0 {
            break;
        }
        if out.len() + size > MAX_BODY {
            return Err("the body is too large to intercept".into());
        }
        while raw.len() < at + size + 2 {
            fill(stream, &mut raw).await?;
        }
        out.extend_from_slice(&raw[at..at + size]);
        at += size + 2;
    }
    *body = out;
    Ok(())
}

async fn fill<S: AsyncRead + Unpin>(stream: &mut S, raw: &mut Vec<u8>) -> Result<(), String> {
    let mut chunk = [0u8; 16 * 1024];
    let n = stream.read(&mut chunk).await.map_err(|err| format!("reading a chunked body failed: {err}"))?;
    if n == 0 {
        return Err("a chunked body ended early".into());
    }
    raw.extend_from_slice(&chunk[..n]);
    Ok(())
}

/// Rebuilds a request: origin-form line, `Host` from the checked authority, hop-by-hop headers
/// dropped, a recomputed `Content-Length`, and `Connection: close`.
fn rebuild(method: &str, target: &str, authority: Option<&str>, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("{method} {target} HTTP/1.1\r\n");
    if let Some(authority) = authority {
        out.push_str(&format!("Host: {authority}\r\n"));
    }
    for (name, value) in headers {
        if is_hop_by_hop(name) || name.eq_ignore_ascii_case("host") {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Rebuilds a response to the client: hop-by-hop headers dropped, a recomputed `Content-Length`,
/// and `Connection: close`.
fn rebuild_response(status: u16, reason: &str, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let reason = if reason.is_empty() { "OK" } else { reason };
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        if is_hop_by_hop(name) {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Whether a header is hop-by-hop (recomputed or dropped when we re-frame the message).
fn is_hop_by_hop(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("proxy-")
        || matches!(
            lower.as_str(),
            "connection" | "keep-alive" | "transfer-encoding" | "content-length" | "te" | "trailer" | "upgrade"
        )
}

/// Finds the end of an HTTP head (the position of the blank line's start, before `\r\n\r\n`).
fn find_crlf2(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// An [`AsyncRead`]/[`AsyncWrite`] that yields a prefix (bytes already read) before the inner
/// stream's own, so the TLS acceptor sees the ClientHello the proxy had to read first.
pub(crate) struct Prepend<S> {
    prefix: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S> Prepend<S> {
    pub(crate) fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self { prefix, at: 0, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Prepend<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.at < self.prefix.len() {
            let remaining = self.prefix.len() - self.at;
            let take = remaining.min(buf.remaining());
            let (at, end) = (self.at, self.at + take);
            buf.put_slice(&self.prefix[at..end]);
            self.at = end;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prepend<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A tiny `.pipe()` so a builder chain can end in `Ok`.
trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

#[cfg(test)]
mod tests;
