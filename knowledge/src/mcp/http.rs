//! MCP over streamable HTTP: each message is a POST, and the answer comes back as one JSON body
//! or as a server-sent event stream that ends with it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};

use super::{MESSAGE_CAP, McpError, Transport};

/// How much of an error page is kept, to say what went wrong.
const BODY_KEPT: usize = 200;
/// How much of an error page is read to get that.
const BODY_READ: usize = 4 * 1024;
/// How long connecting may take: far less than an answer, so a network that drops the traffic
/// does not hold a step up for the whole request timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A server at a URL.
pub(crate) struct Http {
    /// Or why there is none, said when it is first used.
    client: Result<reqwest::Client, String>,
    url: String,
    bearer: Option<String>,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next: AtomicU64,
    timeout: Duration,
}

impl Http {
    /// A server at `url`; with `bearer`, every request carries it as `Authorization: Bearer`.
    pub(crate) fn new(url: &str, bearer: Option<String>, timeout: Duration) -> Self {
        Self {
            client: super::http_client(url).connect_timeout(CONNECT_TIMEOUT).build().map_err(|err| err.to_string()),
            url: url.to_string(),
            bearer,
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            next: AtomicU64::new(1),
            timeout,
        }
    }

    /// Posts `message`; with `wanted`, returns the message that answers that request id.
    async fn post(&self, message: &Value, wanted: Option<u64>) -> Result<Option<Value>, McpError> {
        let client = self.client.as_ref().map_err(|why| McpError::Network(why.clone()))?;
        let mut request = client
            .post(&self.url)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(message.to_string());
        if let Some(bearer) = &self.bearer {
            request = request.header(AUTHORIZATION, format!("Bearer {bearer}"));
        }
        if let Some(session) = self.session.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            request = request.header("Mcp-Session-Id", session);
        }
        if let Some(protocol) = self.protocol.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            request = request.header("MCP-Protocol-Version", protocol);
        }
        let response = request.send().await.map_err(network)?;
        let status = response.status();
        if let Some(session) = response.headers().get("mcp-session-id").and_then(|value| value.to_str().ok()) {
            *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(session.to_string());
        }
        if !status.is_success() {
            let (body, _) = read_body(response, BODY_READ).await.unwrap_or_default();
            let body: String = String::from_utf8_lossy(&body).trim().chars().take(BODY_KEPT).collect();
            return Err(McpError::Http { status: status.as_u16(), body });
        }
        let Some(wanted) = wanted else { return Ok(None) };
        let streamed = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| kind.contains("text/event-stream"));
        if !streamed {
            let (body, whole) = read_body(response, MESSAGE_CAP).await?;
            if !whole {
                return Err(super::too_large());
            }
            let parsed: Value = serde_json::from_str(&String::from_utf8_lossy(&body))
                .map_err(|err| McpError::Protocol(err.to_string()))?;
            return Ok(Some(
                find_answer(parsed, wanted)
                    .ok_or_else(|| McpError::Protocol("the response does not answer the request".into()))?,
            ));
        }
        let mut stream = response.bytes_stream();
        let mut events = Events::default();
        while let Some(chunk) = stream.next().await {
            events.buffer.extend_from_slice(&chunk.map_err(network)?);
            while let Some(data) = events.next() {
                if let Some(answer) =
                    serde_json::from_str::<Value>(&data).ok().and_then(|event| find_answer(event, wanted))
                {
                    return Ok(Some(answer));
                }
            }
            if events.buffer.len() > MESSAGE_CAP {
                return Err(super::too_large());
            }
        }
        Err(McpError::Closed(String::new()))
    }
}

#[async_trait]
impl Transport for Http {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let answer = tokio::time::timeout(self.timeout, self.post(&message, Some(id)))
            .await
            .map_err(|_| McpError::Timeout(self.timeout))??
            .ok_or_else(|| McpError::Protocol("no answer".into()))?;
        let result = super::answer_of(&answer)?;
        if method == "initialize" {
            let version = result.get("protocolVersion").and_then(Value::as_str).map(str::to_string);
            *self.protocol.lock().unwrap_or_else(PoisonError::into_inner) = version;
        }
        Ok(result)
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        tokio::time::timeout(self.timeout, self.post(&message, None))
            .await
            .map_err(|_| McpError::Timeout(self.timeout))?
            .map(|_| ())
    }
}

/// The message in `body` (one, or a batch) that answers request `id`.
fn find_answer(body: Value, id: u64) -> Option<Value> {
    let answers =
        |message: &Value| message.get("id").and_then(Value::as_u64) == Some(id) && message.get("method").is_none();
    match body {
        Value::Array(batch) => batch.into_iter().find(answers),
        message if answers(&message) => Some(message),
        _ => None,
    }
}

fn network(err: reqwest::Error) -> McpError {
    McpError::Network(err.without_url().to_string())
}

/// Reads a body, and says whether that was all of it: past `cap` bytes the rest is left unread.
async fn read_body(mut response: reqwest::Response, cap: usize) -> Result<(Vec<u8>, bool), McpError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        body.extend_from_slice(&chunk);
        if body.len() > cap {
            return Ok((body, false));
        }
    }
    Ok((body, true))
}

/// The server-sent events of a stream as it arrives. It is kept as bytes until an event is whole,
/// because the network may cut it in the middle of a character.
#[derive(Default)]
struct Events {
    buffer: Vec<u8>,
    /// Where to go on looking for the end of the first event: no end starts before this.
    seen: usize,
}

impl Events {
    /// Takes the next complete event off the buffer and returns its data.
    fn next(&mut self) -> Option<String> {
        loop {
            // An event ends with an empty line, so with a `\n` and then `\n` or `\r\n`.
            let end = (self.seen..self.buffer.len()).find_map(|at| match self.buffer.get(at..)? {
                [b'\n', b'\n', ..] => Some((at + 1, at + 2)),
                [b'\n', b'\r', b'\n', ..] => Some((at + 1, at + 3)),
                _ => None,
            });
            let Some((end, next)) = end else {
                // The end may have arrived in part.
                self.seen = self.buffer.len().saturating_sub(2);
                return None;
            };
            let event = String::from_utf8_lossy(&self.buffer[..end]).into_owned();
            self.buffer.drain(..next);
            self.seen = 0;
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|data| data.strip_prefix(' ').unwrap_or(data))
                .collect();
            if !data.is_empty() {
                return Some(data.join("\n"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Events;

    #[test]
    fn events_come_out_whole_however_the_network_cuts_the_stream() {
        let stream = ": hi\r\n\r\ndata: caf\u{e9} \u{1f980}\n\ndata: a\r\ndata: b\r\n\r\ndata: c\n\r\n".as_bytes();
        for size in 1..=stream.len() {
            let mut events = Events::default();
            let mut data = Vec::new();
            for chunk in stream.chunks(size) {
                events.buffer.extend_from_slice(chunk);
                data.extend(std::iter::from_fn(|| events.next()));
            }
            assert_eq!(data, ["caf\u{e9} \u{1f980}", "a\nb", "c"], "in chunks of {size}");
            assert!(events.buffer.is_empty());
        }
    }
}
