//! Tests for the intercepting proxy's pure parts and one in-memory exchange. Linux-only, like the
//! rest of the proxy; the live TLS path needs a Linux CI run.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

#[test]
fn the_ca_generates_and_signs_leaves() {
    let ca = Ca::new().expect("a CA");
    assert!(ca.pem.contains("BEGIN CERTIFICATE"), "the CA cert is PEM");
    // A leaf for a name and for an IP both build a server config.
    ca.server_config("acme.test").expect("a leaf for a name");
    ca.server_config("203.0.113.9").expect("a leaf for an IP");
}

#[test]
fn hop_by_hop_headers_are_dropped() {
    for name in ["Connection", "proxy-authorization", "Transfer-Encoding", "Content-Length", "keep-alive"] {
        assert!(is_hop_by_hop(name), "{name} is hop-by-hop");
    }
    for name in ["Host", "User-Agent", "Cookie", "X-Custom"] {
        assert!(!is_hop_by_hop(name), "{name} is end-to-end");
    }
}

#[test]
fn a_request_is_rebuilt_with_host_length_and_close() {
    let headers = vec![("User-Agent".into(), "x".into()), ("Content-Length".into(), "99".into())];
    let out = rebuild("POST", "/a?b=1", Some("acme.test:8443"), &headers, b"hello");
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("POST /a?b=1 HTTP/1.1\r\n"), "{text}");
    assert!(text.contains("Host: acme.test:8443\r\n"));
    assert!(text.contains("User-Agent: x\r\n"));
    assert!(text.contains("Content-Length: 5\r\n"), "recomputed, not the client's 99");
    assert!(text.contains("Connection: close\r\n\r\n"));
    assert!(text.ends_with("hello"));
}

#[test]
fn a_response_is_rebuilt_with_length_and_close() {
    let headers = vec![("Content-Type".into(), "text/plain".into()), ("Transfer-Encoding".into(), "chunked".into())];
    let out = rebuild_response(404, "Not Found", &headers, b"nope");
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("HTTP/1.1 404 Not Found\r\n"), "{text}");
    assert!(text.contains("Content-Type: text/plain\r\n"));
    assert!(!text.contains("Transfer-Encoding"), "chunked is dropped; the body is re-framed");
    assert!(text.contains("Content-Length: 4\r\n"));
    assert!(text.ends_with("\r\n\r\nnope"));
}

#[tokio::test]
async fn a_request_body_is_read_by_content_length() {
    let mut raw: &[u8] = b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
    let msg = Message::read(&mut raw, true).await.expect("a request");
    assert_eq!(msg.request_line().unwrap(), ("POST".to_string(), "/x".to_string()));
    assert_eq!(msg.body, b"hello", "exactly the declared length, nothing after it");
}

#[tokio::test]
async fn a_chunked_response_is_decoded() {
    let mut raw: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
    let msg = Message::read(&mut raw, false).await.expect("a response");
    assert_eq!(msg.status().unwrap(), 200);
    assert_eq!(msg.body, b"Wikipedia", "chunks joined, decoded");
}

#[tokio::test]
async fn a_response_without_framing_is_read_to_end() {
    let mut raw: &[u8] = b"HTTP/1.1 204 No Content\r\nServer: t\r\n\r\nthe rest until eof";
    let msg = Message::read(&mut raw, false).await.expect("a response");
    assert_eq!(msg.status().unwrap(), 204);
    assert_eq!(msg.body, b"the rest until eof");
}

#[tokio::test]
async fn an_exchange_is_captured_and_relayed() {
    let intercept = Arc::new(Intercept::new().expect("intercept"));
    let (client, mut client_side) = tokio::io::duplex(16 * 1024);
    let (upstream, mut upstream_side) = tokio::io::duplex(16 * 1024);

    // The fake target: read the forwarded request, answer.
    let target = tokio::spawn(async move {
        let mut got = vec![0u8; 4096];
        let n = upstream_side.read(&mut got).await.unwrap();
        let request = String::from_utf8_lossy(&got[..n]).into_owned();
        upstream_side.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi").await.unwrap();
        request
    });

    // The fake client: send a request, read the response.
    let caller = tokio::spawn(async move {
        client_side.write_all(b"GET /p HTTP/1.1\r\nHost: acme.test\r\nX-A: 1\r\n\r\n").await.unwrap();
        let mut got = vec![0u8; 4096];
        let n = client_side.read(&mut got).await.unwrap();
        String::from_utf8_lossy(&got[..n]).into_owned()
    });

    let served = intercept.exchange(client, upstream, "acme.test", 443, true, None).await.expect("served");
    let request_seen = target.await.unwrap();
    let response_seen = caller.await.unwrap();

    assert_eq!(served.method, "GET");
    assert_eq!(served.url, "https://acme.test/p");
    assert!(request_seen.contains("Host: acme.test\r\n"), "{request_seen}");
    assert!(request_seen.contains("X-A: 1\r\n"));
    assert!(response_seen.starts_with("HTTP/1.1 200 OK\r\n"), "{response_seen}");
    assert!(response_seen.ends_with("hi"));

    let captured = intercept.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].url, "https://acme.test/p");
    assert_eq!(captured[0].status, 200);
    assert_eq!(captured[0].response_body, b"hi");
}

#[test]
fn the_store_keeps_only_the_newest() {
    let intercept = Intercept::new().expect("intercept");
    for n in 0..(MAX_EXCHANGES + 5) {
        intercept.push(HttpExchange {
            id: ExchangeId::new(format!("x{n}")),
            method: "GET".into(),
            url: format!("https://acme.test/{n}"),
            request_headers: Vec::new(),
            request_body: Vec::new(),
            status: 200,
            response_headers: Vec::new(),
            response_body: Vec::new(),
            at: Timestamp(0),
        });
    }
    let captured = intercept.captured();
    assert_eq!(captured.len(), MAX_EXCHANGES);
    assert_eq!(captured.last().unwrap().url, format!("https://acme.test/{}", MAX_EXCHANGES + 4), "newest last");
}
