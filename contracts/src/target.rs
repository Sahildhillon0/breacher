//! Target connections (Stage 19, #22): interactive tubes to an engagement's target and the
//! intercepting web proxy, kept apart from the dependency-fetch path of #1. Each is checked against
//! the scope guard (#21) before it opens, and its traffic is logged.

use serde::{Deserialize, Serialize};

use crate::{ExchangeId, Timestamp};

/// A raw connection the agent asks for to a target, for `nc`/pwntools-style interaction (#22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TubeTarget {
    /// The target host.
    pub host: String,
    /// The target port.
    pub port: u16,
    /// Whether the target speaks TLS. The tube carries raw bytes regardless; this is a hint for the
    /// agent and the log, since TLS stays end-to-end between the client and the target.
    #[serde(default)]
    pub tls: bool,
}

/// An open tube (#22): a `127.0.0.1:local_port` inside the sandbox that forwards to the target, so
/// `nc 127.0.0.1 <local_port>` or pwntools `remote("127.0.0.1", <local_port>)` reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TubeInfo {
    /// The local port inside the sandbox that forwards to the target.
    pub local_port: u16,
    /// The target it forwards to.
    pub target: TubeTarget,
}

/// One HTTP request/response the intercepting proxy captured (#22). Bodies are the raw bytes, after
/// the proxy has scrubbed the user's own secrets.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpExchange {
    /// Identifies this exchange, for replay.
    pub id: ExchangeId,
    /// The request method.
    pub method: String,
    /// The full request URL.
    pub url: String,
    /// The request headers, in order.
    pub request_headers: Vec<(String, String)>,
    /// The request body.
    pub request_body: Vec<u8>,
    /// The response status code.
    pub status: u16,
    /// The response headers, in order.
    pub response_headers: Vec<(String, String)>,
    /// The response body.
    pub response_body: Vec<u8>,
    /// When the response came back.
    pub at: Timestamp,
}

impl std::fmt::Debug for HttpExchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpExchange")
            .field("id", &self.id)
            .field("method", &self.method)
            .field("url", &self.url)
            .field("status", &self.status)
            .field("request_body", &format_args!("{} bytes", self.request_body.len()))
            .field("response_body", &format_args!("{} bytes", self.response_body.len()))
            .finish_non_exhaustive()
    }
}

/// A request to (re)send through the intercepting proxy (#22), scope-checked like any target
/// connection. Built fresh, or from a captured [`HttpExchange`] the agent has mutated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRequest {
    /// The request method.
    pub method: String,
    /// The full request URL; its host is scope-checked before the request is sent.
    pub url: String,
    /// The request headers, in order.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// The request body.
    #[serde(default)]
    pub body: Vec<u8>,
}
