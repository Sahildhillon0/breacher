//! The HTTP seam. Production goes through reqwest (rustls on `ring`); tests replay recorded
//! responses, so the default test suite never touches the network.
//!
//! Two rules hold here for every provider, whatever its code does (D-034, D-098):
//! * a request carrying a key (a header marked sensitive) is never sent over plain `http://`
//!   except to this machine;
//! * redirects are never followed: reqwest drops `authorization` on a redirect to another host but
//!   keeps every other header, so `x-api-key` or `x-goog-api-key` would go to whatever host a
//!   redirect names. A 3xx is an error instead.

use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest silence allowed while reading a response. The API sends `ping` events while a
/// model thinks, so a long gap means the connection is gone.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(300);

/// An outgoing request. Deliberately not `Debug`: its headers hold the API key.
pub(crate) struct Request {
    pub(crate) method: Method,
    pub(crate) url: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Post,
}

/// A response whose body arrives as a stream of chunks.
pub(crate) struct Response {
    pub(crate) status: u16,
    /// The `retry-after` header, if any.
    pub(crate) retry_after: Option<String>,
    pub(crate) body: BoxStream<'static, Result<Bytes, String>>,
}

/// Sends one request. `Err` is a transport failure, in words that never include the API key.
#[async_trait]
pub(crate) trait Transport: Send + Sync {
    async fn send(&self, request: Request) -> Result<Response, String>;
}

/// The real network.
pub(crate) struct Http {
    client: reqwest::Client,
}

impl Http {
    pub(crate) fn new() -> Result<Self, String> {
        Self::with_read_timeout(READ_TIMEOUT)
    }

    /// Like [`Http::new`], with a different longest silence while reading.
    pub(crate) fn with_read_timeout(read_timeout: Duration) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(read_timeout)
            .user_agent(concat!("breacher/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| format!("could not set up HTTPS: {}", describe(&err)))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl Transport for Http {
    async fn send(&self, request: Request) -> Result<Response, String> {
        let carries_key = request.headers.values().any(HeaderValue::is_sensitive);
        if carries_key && !may_carry_key(&request.url) {
            return Err(format!("refusing to send a key over plain http to {}; use https", origin(&request.url)));
        }
        let builder = match request.method {
            Method::Get => self.client.get(&request.url),
            Method::Post => self.client.post(&request.url),
        };
        let builder = builder.headers(request.headers);
        let builder = match request.body {
            Some(body) => builder.body(body),
            None => builder,
        };
        let response = builder.send().await.map_err(|err| describe(&err))?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let to = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .map(origin)
                .unwrap_or_else(|| "another address".to_string());
            return Err(format!(
                "the server answered with a redirect (HTTP {status}) to {to}; Breacher doesn't follow redirects, so \
                 the key is never sent anywhere else. Check the server's URL"
            ));
        }
        let retry_after =
            response.headers().get("retry-after").and_then(|value| value.to_str().ok()).map(str::to_string);
        let body = response.bytes_stream().map(|chunk| chunk.map_err(|err| describe(&err))).boxed();
        Ok(Response { status, retry_after, body })
    }
}

/// A reqwest error and its causes, without the URL's query (there is none) or any header.
fn describe(err: &reqwest::Error) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// Whether a request with a key may go to `url`: https anywhere, plain http only to this machine.
pub(crate) fn may_carry_key(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://") || (lower.starts_with("http://") && is_loopback(url))
}

/// Whether a URL's host is this machine.
pub(crate) fn is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // A user name before `@` is not the host.
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        authority.rsplit_once(':').map_or(authority, |(host, _)| host)
    };
    // An address only when it parses as one: a name like `127.evil.example` is a name, sent
    // wherever DNS says, so it is not this machine.
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The scheme and host of a URL, for messages: never its path or query, where a key could be.
pub(crate) fn origin(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    if scheme.is_empty() { authority.to_string() } else { format!("{scheme}://{authority}") }
}

/// Builds a header value; the API key is marked sensitive so it never shows in debug output.
pub(crate) fn header(headers: &mut HeaderMap, name: &'static str, value: &str, sensitive: bool) -> Result<(), String> {
    let mut value = HeaderValue::from_str(value).map_err(|_| format!("the {name} header has invalid characters"))?;
    value.set_sensitive(sensitive);
    headers.insert(HeaderName::from_static(name), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-request HTTP server on 127.0.0.1: answers `reply` and hands back what it was sent.
    async fn server(reply: String) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let Ok(Ok((mut socket, _))) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await else {
                return String::new();
            };
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
            }
            let _ = socket.write_all(reply.as_bytes()).await;
            String::from_utf8_lossy(&seen).into_owned()
        });
        (url, task)
    }

    fn keyed(url: String, name: &'static str) -> Request {
        let mut headers = HeaderMap::new();
        header(&mut headers, name, "AIza-secret-key-0123456789", true).unwrap();
        Request { method: Method::Get, url, headers, body: None }
    }

    #[tokio::test]
    async fn a_redirect_to_another_host_never_carries_the_key() {
        // The second server: where the redirect points. It must never see the key.
        let (second, seen_by_second) = server("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}".into()).await;
        let second = second.replace("127.0.0.1", "localhost");
        let (first, seen_by_first) = server(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {second}/v1beta/models\r\ncontent-length: 0\r\n\r\n"
        ))
        .await;
        let http = Http::new().unwrap();
        // `x-goog-api-key` is the case reqwest itself wouldn't strip on a cross-host redirect.
        let err = match http.send(keyed(format!("{first}/v1beta/models"), "x-goog-api-key")).await {
            Err(err) => err,
            Ok(response) => panic!("a redirect must not be followed (HTTP {})", response.status),
        };
        assert!(err.contains("redirect (HTTP 307)") && !err.contains("AIza"), "{err}");
        assert!(seen_by_first.await.unwrap().contains("AIza-secret-key"), "the first server got the request");
        assert_eq!(seen_by_second.await.unwrap(), "", "the second server was never contacted");
    }

    #[tokio::test]
    async fn a_key_never_goes_over_plain_http_to_another_machine() {
        let http = Http::new().unwrap();
        for url in [
            "http://example.com/v1/models",
            "http://10.0.0.5:1234/v1",
            "http://user@evil.example/x",
            "HTTP://Example.com/",
        ] {
            let Err(err) = http.send(keyed(url.into(), "x-goog-api-key")).await else { panic!("sent to {url}") };
            assert!(err.contains("refusing to send a key over plain http"), "{err}");
            assert!(!err.contains("/v1") && !err.contains("AIza"), "only the origin is named: {err}");
        }
        assert!(may_carry_key("https://generativelanguage.googleapis.com/v1beta"));
        assert!(may_carry_key("http://localhost:1234/v1") && may_carry_key("http://127.0.0.1:8080"));
        assert!(may_carry_key("http://[::1]:11434/v1"));
        assert!(!may_carry_key("http://localhost.evil.example/v1"));
        assert!(!may_carry_key("http://127.evil.example/v1"), "a name that starts like an address is a name");
        assert!(!may_carry_key("http://127.0.0.1.evil.example/v1"));
        assert!(may_carry_key("http://127.0.0.2:8080/v1"), "all of 127/8 is this machine");
        assert!(!may_carry_key("http://127.0.0.1@evil.example/v1"));
        assert!(!may_carry_key("ftp://example.com"));
    }

    #[test]
    fn origins_name_no_path_or_query() {
        assert_eq!(origin("https://h.example:8443/v1/x?key=AIza123"), "https://h.example:8443");
        assert_eq!(origin("http://u:p@h.example/x"), "http://h.example");
    }
}
