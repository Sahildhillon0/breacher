//! A private MCP client: JSON-RPC 2.0 to a server over a child process's stdio or over streamable
//! HTTP, enough for a source to list a server's tools and call them. Nothing outside this crate
//! sees the protocol; a source turns what it gets into the contract's terms.

mod http;
mod link;
mod stdio;
#[cfg(test)]
pub(crate) mod tests;
mod tree;

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

pub(crate) use http::Http;
pub(crate) use link::{Link, RETRY_AFTER, Up};
pub(crate) use stdio::{Spawn, Stdio};
pub(crate) use tree::Tree;

/// The protocol revision the client speaks; a server may answer with an older one it knows.
const PROTOCOL: &str = "2025-06-18";
/// How long one request may take before the server counts as not answering.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// The most pages of tools one server may list.
const MAX_TOOL_PAGES: usize = 20;
/// The largest message read from a server: room for an answer full of images, not for one that
/// never ends.
const MESSAGE_CAP: usize = 32 * 1024 * 1024;

/// Why a request to a server failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum McpError {
    #[error("could not start `{program}`: {why}")]
    Spawn { program: String, why: String },
    #[error("the server closed the connection{0}")]
    Closed(String),
    #[error("the server did not answer within {} s", .0.as_secs())]
    Timeout(Duration),
    #[error("the server answered with an error ({code}): {message}")]
    Rpc { code: i64, message: String },
    #[error("the server answered HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("could not reach the server: {0}")]
    Network(String),
    #[error("the server's answer was not understood: {0}")]
    Protocol(String),
}

/// How requests get to a server and answers come back.
#[async_trait]
pub(crate) trait Transport: Send + Sync {
    /// Sends a request and returns its result, or the error the server answered with.
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError>;
    /// Sends a notification, which has no answer.
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError>;
}

/// What a JSON-RPC response says: its result, or the error it carries.
fn answer_of(message: &Value) -> Result<Value, McpError> {
    if let Some(error) = message.get("error") {
        return Err(McpError::Rpc {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error.get("message").and_then(Value::as_str).unwrap_or("no message").to_string(),
        });
    }
    message
        .get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol("a response has neither `result` nor `error`".into()))
}

/// The error for a message past [`MESSAGE_CAP`].
fn too_large() -> McpError {
    McpError::Protocol(format!("it is too large (over {} MiB)", MESSAGE_CAP >> 20))
}

/// A tool a server lists.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// What a tool call came back with: its text, and whether the tool says it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

/// A connection to one server, past its handshake.
pub(crate) struct Client {
    transport: Box<dyn Transport>,
}

impl Client {
    /// Shakes hands with the server behind `transport`.
    pub(crate) async fn connect(transport: impl Transport + 'static) -> Result<Self, McpError> {
        let hello = json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "breacher", "version": env!("CARGO_PKG_VERSION") },
        });
        let answer = transport.request("initialize", hello).await?;
        if !answer.is_object() {
            return Err(McpError::Protocol("`initialize` did not answer with an object".into()));
        }
        transport.notify("notifications/initialized", json!({})).await?;
        Ok(Self { transport: Box::new(transport) })
    }

    /// Every tool the server lists.
    pub(crate) async fn tools(&self) -> Result<Vec<McpTool>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
            let page = self.transport.request("tools/list", params).await?;
            let listed = page
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| McpError::Protocol("`tools/list` has no `tools` list".into()))?;
            for tool in listed {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpError::Protocol("a tool has no name".into()))?;
                tools.push(McpTool {
                    name: name.to_string(),
                    description: tool.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                    input_schema: tool.get("inputSchema").cloned().unwrap_or_else(|| json!({ "type": "object" })),
                });
            }
            cursor = page.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// Calls a tool. The text parts of its answer are joined; any other part is named, not shown.
    pub(crate) async fn call(&self, name: &str, arguments: Value) -> Result<ToolResult, McpError> {
        let answer = self.transport.request("tools/call", json!({ "name": name, "arguments": arguments })).await?;
        let is_error = answer.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let parts = answer.get("content").and_then(Value::as_array);
        let text = match parts {
            Some(parts) if !parts.is_empty() => parts
                .iter()
                .map(|part| {
                    match (part.get("type").and_then(Value::as_str), part.get("text").and_then(Value::as_str)) {
                        (Some("text"), Some(text)) => text.to_string(),
                        (Some(kind), _) => format!("[{kind} content left out]"),
                        (None, _) => "[content left out]".to_string(),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => answer.get("structuredContent").map(Value::to_string).unwrap_or_default(),
        };
        Ok(ToolResult { text, is_error })
    }
}

/// A server URL Breacher may use: http only to this machine, https anywhere. A local server is
/// often plain http, but a secret must never go in the clear to another machine. The URL comes
/// back without a trailing slash.
pub(crate) fn checked_base(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(format!("the server URL `{url}` needs http:// or https://"));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("the server URL `{url}` is not http or https"));
    }
    // The parser would take the next part of the path for the host.
    if rest.is_empty() || rest.starts_with(['/', '\\']) {
        return Err(format!("the server URL `{url}` has no host"));
    }
    // The host is read as the request will read it, so the two can't disagree about where it is.
    let parsed = reqwest::Url::parse(url).map_err(|err| format!("the server URL `{url}` is not understood: {err}"))?;
    if scheme == "http" && !on_this_machine(&parsed) {
        return Err(format!("the server at `{url}` is not on this machine: plain http is only used for a local one"));
    }
    Ok(url.to_string())
}

fn on_this_machine(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// An HTTP client for the server at `url`. What is meant for this machine stays on it: neither a
/// proxy (which gets even loopback requests unless `NO_PROXY` names them) nor a redirect takes it
/// elsewhere. A server on another machine is reached as the system says.
pub(crate) fn http_client(url: &str) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if !reqwest::Url::parse(url).is_ok_and(|url| on_this_machine(&url)) {
        return builder;
    }
    builder.no_proxy().redirect(reqwest::redirect::Policy::custom(|attempt| {
        // As many as reqwest follows by default.
        if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else if on_this_machine(attempt.url()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    }))
}
