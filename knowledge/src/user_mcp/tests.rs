//! Tests against a stand-in MCP server (over HTTP) and fixture folders, never a real one.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use breacher_contracts::conformance::knowledge::run;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeError, NetworkAccess, OpenService, Outcome, Sandbox, SandboxAction,
    SandboxCapabilities, SandboxError, Secret, Service, ServiceEvent, ServiceSpec, SourceId, SourceStatus,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// A stand-in MCP server: it answers `initialize`, `tools/list` (one `echo` tool) and
/// `tools/call`, and keeps every request it got.
struct Stand {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stand {
    fn requests(&self) -> String {
        self.seen.lock().unwrap().join("\n")
    }
}

async fn stand() -> Stand {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let log = log.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                log.lock().unwrap().push(request.clone());
                let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
                let message: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
                let Some(id) = message.get("id").cloned() else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let method = message.get("method").and_then(serde_json::Value::as_str).unwrap_or("");
                let result = match method {
                    "initialize" => serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "stand-in", "version": "1" }
                    }),
                    "tools/list" => serde_json::json!({ "tools": [{
                        "name": "echo",
                        "description": "Say it back.",
                        "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                    }]}),
                    "tools/call" => serde_json::json!({ "content": [{ "type": "text", "text": format!(
                        "echo: {}",
                        message.pointer("/params/arguments/text").and_then(serde_json::Value::as_str).unwrap_or("")
                    )}]}),
                    _ => serde_json::json!({}),
                };
                let mut answer = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
                if message.pointer("/params/arguments/text").is_some_and(|text| text == "refuse") {
                    answer = serde_json::json!({ "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32602, "message": "Invalid params" } });
                }
                let answer = answer.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    Stand { url, seen }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer);
        if let Some(end) = text.find("\r\n\r\n") {
            let length: usize = text[..end]
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("content-length:").and_then(|value| value.trim().parse().ok())
                })
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn http(url: &str, read_only: bool) -> ServerConfig {
    ServerConfig { name: "stand".into(), transport: Transport::Http { url: url.into(), key: None }, read_only }
}

fn workspace() -> WorkspaceInfo {
    WorkspaceInfo { name: "w".into(), root: PathBuf::from("/nowhere") }
}

#[tokio::test]
async fn a_server_offers_its_tools_and_calls_them() {
    let stand = stand().await;
    let mcp = UserMcp::new(vec![http(&stand.url, false)], PathBuf::from("/nowhere"));
    let sources = mcp.sources().await;
    assert_eq!(sources[0].id, SourceId::new("stand"));
    assert_eq!(sources[0].status, SourceStatus::Ready);
    let tools = mcp.tools().await;
    assert_eq!(tools.len(), 1);
    assert_eq!((tools[0].source.as_str(), tools[0].name.as_str()), ("stand", "echo"));
    assert!(tools[0].mutating, "mutating unless marked read-only");
    let seen = mcp
        .call(ActionId::new("a"), &SourceId::new("stand"), "echo", serde_json::json!({ "text": "hi" }))
        .await
        .unwrap();
    assert!(matches!(seen.outcome, Outcome::Text { content } if content == "echo: hi"));
    let err = mcp.call(ActionId::new("a"), &SourceId::new("stand"), "nope", serde_json::json!({})).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::UnknownTool { .. }), "{err:?}");
    let err = mcp.call(ActionId::new("a"), &SourceId::new("ghost"), "echo", serde_json::json!({})).await.unwrap_err();
    assert_eq!(err, KnowledgeError::SourceUnavailable(SourceId::new("ghost")));
    let entry = KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] };
    let err = mcp.record(ActionId::new("a"), &SourceId::new("stand"), entry).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::Unsupported(_)), "{err:?}");
    assert!(mcp.primer(&workspace()).await.unwrap().sections.is_empty());
}

#[tokio::test]
async fn a_server_that_answers_a_call_with_an_error_stays_connected() {
    let stand = stand().await;
    let mcp = UserMcp::new(vec![http(&stand.url, false)], PathBuf::from("/nowhere"));
    let id = SourceId::new("stand");
    for _ in 0..2 {
        let refused = mcp.call(ActionId::new("a"), &id, "echo", serde_json::json!({ "text": "refuse" })).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("Invalid params"), "{refused}");
    }
    assert_eq!(mcp.sources().await[0].status, SourceStatus::Ready);
    assert_eq!(stand.requests().matches("\"initialize\"").count(), 1, "the same connection served both calls");
}

#[tokio::test]
async fn a_read_only_server_has_read_only_tools_and_conforms() {
    let stand = stand().await;
    let mcp = UserMcp::new(vec![http(&stand.url, true)], PathBuf::from("/nowhere"));
    assert!(mcp.tools().await.iter().all(|tool| !tool.mutating));
    run(&mcp).await;
}

#[tokio::test]
async fn a_key_is_sent_as_a_bearer_and_never_shown() {
    let stand = stand().await;
    let key = Secret::new("mcp-test-key-1234");
    let config = ServerConfig {
        name: "stand".into(),
        transport: Transport::Http { url: stand.url.clone(), key: Some(key.clone()) },
        read_only: false,
    };
    assert!(!format!("{config:?}").contains("mcp-test-key-1234"), "a key is never printed");
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    let _ = mcp.tools().await;
    assert!(stand.requests().to_lowercase().contains("authorization: bearer mcp-test-key-1234"));
}

#[tokio::test]
async fn a_server_that_cant_be_reached_is_an_error_that_says_why() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mcp = UserMcp::new(vec![http(&format!("http://127.0.0.1:{port}/mcp"), false)], PathBuf::from("/nowhere"));
    assert!(mcp.tools().await.is_empty());
    let id = SourceId::new("stand");
    let err = mcp.call(ActionId::new("a"), &id, "echo", serde_json::json!({})).await.unwrap_err();
    assert!(matches!(&err, KnowledgeError::Other(why) if why.contains("stand")), "{err:?}");
    assert!(matches!(mcp.sources().await[0].status, SourceStatus::Error(_)));
}

#[tokio::test]
async fn a_stdio_server_whose_program_is_missing_says_so() {
    let config = ServerConfig {
        name: "gone".into(),
        transport: Transport::Stdio { command: "breacher-no-such-program-anywhere".into(), args: vec![], env: vec![] },
        read_only: false,
    };
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    let sources = mcp.sources().await;
    assert!(matches!(&sources[0].status, SourceStatus::Error(why) if why.contains("not on PATH")));
    assert!(mcp.tools().await.is_empty());
}

#[tokio::test]
async fn a_key_never_goes_over_plain_http_to_another_machine() {
    let config = ServerConfig {
        name: "far".into(),
        transport: Transport::Http { url: "http://memory.example/mcp".into(), key: Some(Secret::new("k-1234")) },
        read_only: false,
    };
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    assert!(mcp.tools().await.is_empty());
    let sources = mcp.sources().await;
    assert!(
        matches!(&sources[0].status, SourceStatus::Error(why) if why.contains("not on this machine")),
        "{:?}",
        sources[0].status
    );
}

/// A sandbox whose service is a stand-in MCP server on the far end of two channels: what
/// the service is given (program, credentials) is recorded for the test to see.
struct StubSandbox {
    seen: Arc<Mutex<Vec<(String, String)>>>,
    /// Whether the stand-in server dies on `tools/call` (sending `Closed`) instead of answering.
    crash_on_call: bool,
}

struct StubService {
    input: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    events: tokio::sync::mpsc::UnboundedSender<ServiceEvent>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl StubService {
    fn end(&self) {
        if !self.closed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = self.events.send(ServiceEvent::Closed { reason: "it was closed".into() });
        }
    }
}

#[async_trait::async_trait]
impl Service for StubService {
    async fn write(&self, bytes: &[u8]) -> Result<(), SandboxError> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("the service has ended".into()));
        }
        self.input.send(bytes.to_vec()).map_err(|_| SandboxError::Unavailable("the service has ended".into()))
    }

    async fn close(&self) -> Result<(), SandboxError> {
        self.end();
        Ok(())
    }
}

impl Drop for StubService {
    fn drop(&mut self) {
        self.end();
    }
}

#[async_trait::async_trait]
impl Sandbox for StubSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            backend: "stub".into(),
            isolated: true,
            network: NetworkAccess::Unrestricted,
            jobs: false,
            terminal: false,
            checkpoints: false,
            lsp: false,
            services: true,
            toolkit: Vec::new(),
            actions: vec![],
        }
    }

    async fn execute(
        &self,
        _id: ActionId,
        _action: SandboxAction,
    ) -> Result<breacher_contracts::Observation, SandboxError> {
        Err(SandboxError::Unsupported("the stub runs no actions".into()))
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn start_service(&self, spec: ServiceSpec) -> Result<OpenService, SandboxError> {
        self.seen
            .lock()
            .unwrap()
            .push((spec.program, spec.env.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join(",")));
        let (input_tx, mut input) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel::<ServiceEvent>();
        let program_events = events_tx.clone();
        let crash_on_call = self.crash_on_call;
        tokio::spawn(async move {
            let mut buffered = String::new();
            while let Some(chunk) = input.recv().await {
                buffered.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(at) = buffered.find('\n') {
                    let line: String = buffered.drain(..=at).collect();
                    let Ok(message) = serde_json::from_str::<serde_json::Value>(line.trim()) else { continue };
                    let Some(id) = message.get("id").cloned() else { continue };
                    let method = message.get("method").and_then(serde_json::Value::as_str).unwrap_or("");
                    if crash_on_call && method == "tools/call" {
                        let _ = program_events.send(ServiceEvent::Closed {
                            reason: "the service exited with code 1 (boom: out of memory)".into(),
                        });
                        return;
                    }
                    let result = match method {
                        "initialize" => serde_json::json!({
                            "protocolVersion": "2025-06-18", "capabilities": {},
                            "serverInfo": { "name": "stub", "version": "1" }
                        }),
                        "tools/list" => serde_json::json!({ "tools": [{
                            "name": "echo", "description": "Say it back.",
                            "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                        }]}),
                        "tools/call" => serde_json::json!({ "content": [{ "type": "text", "text": format!(
                            "echo: {}",
                            message.pointer("/params/arguments/text").and_then(serde_json::Value::as_str).unwrap_or("")
                        )}]}),
                        _ => serde_json::json!({}),
                    };
                    let answer = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                    let _ = program_events.send(ServiceEvent::Output(format!("{answer}\n").into_bytes()));
                }
            }
        });
        let service = StubService {
            input: input_tx,
            events: events_tx,
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let events =
            futures::stream::unfold(events_rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) });
        Ok(OpenService { service: Box::new(service), events: Box::pin(events) })
    }
}

#[tokio::test]
async fn a_sandboxed_server_is_started_in_the_sandbox_with_its_credentials() {
    let started = Arc::new(Mutex::new(Vec::new()));
    let sandbox: Arc<dyn Sandbox> = Arc::new(StubSandbox { seen: Arc::clone(&started), crash_on_call: false });
    let config = ServerConfig {
        name: "boxed".into(),
        transport: Transport::Sandbox {
            sandbox,
            command: "stand-in".into(),
            args: vec!["--serve".into()],
            env: vec![("TOKEN".into(), Secret::new("sekret-1234"))],
        },
        read_only: false,
    };
    assert!(!format!("{config:?}").contains("sekret-1234"), "a key is never printed");
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    let tools = mcp.tools().await;
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert!(tools[0].mutating);
    let seen = mcp
        .call(ActionId::new("a"), &SourceId::new("boxed"), "echo", serde_json::json!({ "text": "hi" }))
        .await
        .unwrap();
    assert!(matches!(seen.outcome, Outcome::Text { content } if content == "echo: hi"));
    assert_eq!(
        started.lock().unwrap().clone(),
        [("stand-in".to_string(), "TOKEN=sekret-1234".to_string())],
        "the sandbox got the program and its credential, and nothing else"
    );
}

#[tokio::test]
async fn a_server_that_dies_mid_request_fails_the_call_at_once_with_its_reason() {
    let sandbox: Arc<dyn Sandbox> =
        Arc::new(StubSandbox { seen: Arc::new(Mutex::new(Vec::new())), crash_on_call: true });
    let config = ServerConfig {
        name: "crashy".into(),
        transport: Transport::Sandbox { sandbox, command: "stand-in".into(), args: vec![], env: vec![] },
        read_only: false,
    };
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    assert_eq!(mcp.tools().await.len(), 1, "the handshake and tool list worked");
    let started = std::time::Instant::now();
    let err = mcp
        .call(ActionId::new("a"), &SourceId::new("crashy"), "echo", serde_json::json!({ "text": "hi" }))
        .await
        .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "a dead server must fail the call at once, not after the request timeout"
    );
    assert!(err.to_string().contains("boom"), "the reason carries the server's last words: {err}");
}
