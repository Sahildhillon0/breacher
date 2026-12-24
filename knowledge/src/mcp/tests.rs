//! The MCP client against servers that are scripted: in this process over a pair of pipes, in a
//! child process, and over HTTP on a local port.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, duplex, split};
use tokio::net::TcpListener;

use super::link::RETRY_AFTER;
use super::{
    Client, Http, Link, MESSAGE_CAP, McpError, McpTool, Spawn, Stdio, ToolResult, Transport, Tree, checked_base,
};

const QUICK: Duration = Duration::from_millis(300);
pub(crate) const CHILD_ENV: &str = "BREACHER_MCP_TEST_CHILD";

/// What a scripted server does with a request.
pub(crate) enum Reply {
    Result(Value),
    Error(i64, &'static str),
    Silent,
    Hangup,
}

/// The handshake and a two-page tool list, which every scripted server shares.
fn standard(method: &str, params: &Value) -> Option<Reply> {
    Some(match method {
        "initialize" => Reply::Result(json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "scripted", "version": "1" },
            "instructions": "ask it who calls what",
        })),
        "tools/list" if params.get("cursor").is_none() => Reply::Result(json!({
            "tools": [{ "name": "explore", "description": "Explores.", "inputSchema": { "type": "object" } }],
            "nextCursor": "page-2",
        })),
        "tools/list" => Reply::Result(json!({ "tools": [{ "name": "status" }] })),
        "tools/call" => match params["name"].as_str() {
            Some("explore") => Reply::Result(json!({
                "content": [
                    { "type": "text", "text": format!("callers of {}", params["arguments"]["query"].as_str().unwrap_or("?")) },
                    { "type": "image", "data": "AAAA", "mimeType": "image/png" },
                ],
            })),
            Some("broken") => {
                Reply::Result(json!({ "content": [{ "type": "text", "text": "it failed" }], "isError": true }))
            }
            Some("silent") => Reply::Silent,
            Some("hangup") => Reply::Hangup,
            _ => Reply::Error(-32602, "unknown tool"),
        },
        _ => return None,
    })
}

/// Serves the pipes' other end until the client goes away, answering each request as `reply` says.
async fn serve(
    reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    reply: impl Fn(&str, &Value) -> Option<Reply>,
    banner: bool,
) {
    if banner {
        let _ = writer.write_all(b"starting up... M\xf6chten\n").await;
    }
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let (Some(id), Some(method)) = (message.get("id"), message.get("method").and_then(Value::as_str)) else {
            continue;
        };
        let out = match reply(method, &message["params"]) {
            Some(Reply::Result(result)) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Some(Reply::Error(code, text)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } })
            }
            Some(Reply::Silent) => continue,
            Some(Reply::Hangup) => return,
            None => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }),
        };
        let _ = writer.write_all(format!("{out}\n").as_bytes()).await;
    }
}

fn scripted(banner: bool, timeout: Duration) -> Stdio {
    let (client_read, server_write) = duplex(64 * 1024);
    let (server_read, client_write) = duplex(64 * 1024);
    tokio::spawn(serve(server_read, server_write, standard, banner));
    Stdio::over(client_read, client_write, timeout)
}

#[tokio::test]
async fn a_client_shakes_hands_lists_every_page_of_tools_and_calls_one() {
    let client = Client::connect(scripted(false, QUICK)).await.unwrap();
    let tools = client.tools().await.unwrap();
    assert_eq!(
        tools,
        [
            McpTool {
                name: "explore".into(),
                description: "Explores.".into(),
                input_schema: json!({ "type": "object" })
            },
            McpTool { name: "status".into(), description: String::new(), input_schema: json!({ "type": "object" }) },
        ]
    );
    let result = client.call("explore", json!({ "query": "parse" })).await.unwrap();
    assert_eq!(result, ToolResult { text: "callers of parse\n[image content left out]".into(), is_error: false });
}

#[tokio::test]
async fn what_a_tool_says_failed_and_what_a_server_refuses_are_different_answers() {
    let client = Client::connect(scripted(false, QUICK)).await.unwrap();
    assert_eq!(
        client.call("broken", json!({})).await.unwrap(),
        ToolResult { text: "it failed".into(), is_error: true }
    );
    let refused = client.call("nothing", json!({})).await.unwrap_err();
    assert!(matches!(refused, McpError::Rpc { code: -32602, .. }), "{refused:?}");
}

#[tokio::test]
async fn text_that_is_not_a_message_nor_even_utf_8_on_stdout_is_skipped() {
    let client = Client::connect(scripted(true, QUICK)).await.unwrap();
    assert_eq!(client.tools().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_server_that_does_not_answer_times_out_and_the_connection_stays_usable() {
    let client = Client::connect(scripted(false, QUICK)).await.unwrap();
    let slow = client.call("silent", json!({})).await.unwrap_err();
    assert!(matches!(slow, McpError::Timeout(_)), "{slow:?}");
    assert_eq!(
        client.call("explore", json!({ "query": "x" })).await.unwrap().text,
        "callers of x\n[image content left out]"
    );
}

#[tokio::test]
async fn a_server_that_goes_away_is_closed_for_this_request_and_every_later_one() {
    let client = Client::connect(scripted(false, Duration::from_secs(5))).await.unwrap();
    let gone = client.call("hangup", json!({})).await.unwrap_err();
    assert!(matches!(gone, McpError::Closed(_)), "{gone:?}");
    let later = client.tools().await.unwrap_err();
    assert!(matches!(later, McpError::Closed(_)), "{later:?}");
}

#[tokio::test]
async fn a_request_of_the_servers_own_is_answered_so_it_never_waits_on_the_client() {
    let (client_read, mut server_write) = duplex(4096);
    let (server_read, client_write) = duplex(4096);
    let _client = Stdio::over(client_read, client_write, QUICK);
    server_write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"s1\",\"method\":\"ping\"}\n").await.unwrap();
    server_write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"s2\",\"method\":\"roots/list\"}\n").await.unwrap();
    let mut lines = BufReader::new(server_read).lines();
    let ping: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!((ping["id"].clone(), ping["result"].clone()), (json!("s1"), json!({})));
    let roots: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(roots["error"]["code"], -32601);
}

/// Serves this process's stdin and stdout until stdin closes, answering each request as `reply`
/// says: what a scripted server that runs as a child process does.
pub(crate) fn serve_blocking(reply: impl Fn(&str, &Value) -> Option<Reply>) {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap()) else { continue };
        let (Some(id), Some(method)) = (message.get("id"), message.get("method").and_then(Value::as_str)) else {
            continue;
        };
        let out = match reply(method, &message["params"]) {
            Some(Reply::Result(result)) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Some(Reply::Error(code, text)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } })
            }
            Some(Reply::Silent) => continue,
            Some(Reply::Hangup) => return,
            None => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }),
        };
        writeln!(stdout, "\n{out}").unwrap();
        stdout.flush().unwrap();
    }
}

/// How to start this test binary again as a server that runs the test `test` (which only does
/// anything when [`CHILD_ENV`] is set).
pub(crate) fn child_spec(test: &str, cwd: PathBuf) -> Spawn {
    let mut env: Vec<(String, String)> = ["PATH", "SYSTEMROOT", "TMPDIR", "TEMP"]
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect();
    env.push((CHILD_ENV.into(), "1".into()));
    Spawn {
        program: std::env::current_exe().unwrap(),
        args: ["--exact", test, "--nocapture", "--test-threads=1"].map(String::from).to_vec(),
        cwd,
        env,
    }
}

#[test]
fn child_server() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    serve_blocking(|method, params| {
        if params["name"] == "crash" {
            std::io::stderr().write_all(b"M\xf6chten\r\nthe child fell over\n").unwrap();
            std::process::exit(3);
        }
        if params["name"] == "env" {
            let seen = std::env::var_os("CARGO_MANIFEST_DIR").is_some();
            return Some(Reply::Result(json!({ "content": [{ "type": "text", "text": seen.to_string() }] })));
        }
        standard(method, params)
    });
}

#[tokio::test]
async fn a_child_process_is_a_server_and_its_stderr_says_why_it_stopped() {
    let spec = child_spec("mcp::tests::child_server", std::env::temp_dir());
    let client = Client::connect(Stdio::spawn(&spec, Duration::from_secs(20)).unwrap()).await.unwrap();
    assert_eq!(client.tools().await.unwrap().len(), 2);
    let crashed = client.call("crash", json!({})).await.unwrap_err();
    assert!(matches!(&crashed, McpError::Closed(said) if said.contains("the child fell over")), "{crashed:?}");
}

#[tokio::test]
async fn a_child_is_given_only_the_environment_it_was_told_to_have() {
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some(), "cargo sets it while it runs the tests");
    let spec = child_spec("mcp::tests::child_server", std::env::temp_dir());
    let client = Client::connect(Stdio::spawn(&spec, Duration::from_secs(20)).unwrap()).await.unwrap();
    assert_eq!(client.call("env", json!({})).await.unwrap().text, "false");
}

#[tokio::test]
async fn a_program_that_does_not_exist_is_a_clear_error() {
    let spec = Spawn {
        program: "/nowhere/breacher-no-such-server".into(),
        args: vec![],
        cwd: std::env::temp_dir(),
        env: vec![],
    };
    let err = Stdio::spawn(&spec, QUICK).err().expect("no such program");
    assert!(matches!(&err, McpError::Spawn { program, .. } if program.contains("breacher-no-such-server")), "{err:?}");
}

#[tokio::test]
async fn a_message_that_never_ends_closes_the_connection_instead_of_filling_the_memory() {
    let (client_read, mut server_write) = duplex(1024 * 1024);
    let (_server_read, client_write) = duplex(4096);
    let stdio = Stdio::over(client_read, client_write, Duration::from_secs(60));
    let flood = async {
        let chunk = vec![b'x'; 1024 * 1024];
        while server_write.write_all(&chunk).await.is_ok() {}
    };
    let (answer, ()) = tokio::join!(stdio.request("tools/list", json!({})), flood);
    assert!(matches!(&answer, Err(McpError::Protocol(why)) if why.contains("too large")), "{answer:?}");
}

/// A folder that is removed when it goes out of scope.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("breacher-mcp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const BEATS: &str = "beats";

/// Runs as what a launcher starts: it adds to a file for some seconds, whatever its stdin does.
#[test]
fn child_heartbeat() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    for _ in 0..200 {
        std::fs::OpenOptions::new().create(true).append(true).open(BEATS).unwrap().write_all(b".").unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Runs as a launcher, as `npx` is: it starts the real program and waits for it.
#[test]
fn child_launcher() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let null = std::process::Stdio::null;
    let mut real = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "mcp::tests::child_heartbeat"])
        .stdin(null())
        .stdout(null())
        .stderr(null())
        .spawn()
        .unwrap();
    real.wait().unwrap();
}

fn beats(dir: &Path) -> u64 {
    std::fs::metadata(dir.join(BEATS)).map_or(0, |file| file.len())
}

async fn wait_for_a_beat(dir: &Path) {
    let started = Instant::now();
    while beats(dir) == 0 {
        assert!(started.elapsed() < Duration::from_secs(15), "the real program did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn assert_the_beats_stop(dir: &Path) {
    let started = Instant::now();
    loop {
        let before = beats(dir);
        tokio::time::sleep(Duration::from_secs(1)).await;
        if beats(dir) == before {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(8), "the real program outlived its launcher");
    }
}

#[tokio::test]
async fn dropping_a_server_ends_what_its_launcher_started() {
    let dir = Scratch::new("server-tree");
    let stdio = Stdio::spawn(&child_spec("mcp::tests::child_launcher", dir.0.clone()), QUICK).unwrap();
    wait_for_a_beat(&dir.0).await;
    drop(stdio);
    assert_the_beats_stop(&dir.0).await;
}

#[tokio::test]
async fn giving_up_on_a_program_ends_what_its_launcher_started() {
    let dir = Scratch::new("program-tree");
    let program = Tree::spawn(&child_spec("mcp::tests::child_launcher", dir.0.clone())).unwrap();
    tokio::select! {
        ran = program.output() => panic!("it ended by itself: {ran:?}"),
        () = wait_for_a_beat(&dir.0) => {}
    }
    assert_the_beats_stop(&dir.0).await;
}

/// The default Node.js is in `C:\Program Files`, and a workspace may be called `R&D`.
#[cfg(windows)]
#[tokio::test]
async fn a_batch_file_gets_its_arguments_whole_whatever_is_in_them_or_in_its_path() {
    let dir = Scratch::new("batch");
    let folder = dir.0.join("with a space & more");
    std::fs::create_dir(&folder).unwrap();
    for name in ["say.cmd", "SAY2.CMD"] {
        std::fs::write(folder.join(name), "@echo %1 %2 %3\r\n").unwrap();
        let spawn = Spawn {
            program: folder.join(name),
            args: ["a b", r"C:\work\R&D\app", "https://host/x?a=1&b=%PATH%"].map(String::from).to_vec(),
            cwd: folder.clone(),
            env: vec![("PATH".into(), "expanded".into())],
        };
        let ran = Tree::spawn(&spawn).unwrap().output().await.unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        assert_eq!(said.trim(), r#""a b" "C:\work\R&D\app" "https://host/x?a=1&b=%PATH%""#, "{ran:?}");
    }
}

#[test]
fn a_server_that_did_not_start_rests_before_the_tool_list_tries_it_again() {
    let mut link = Link::default();
    assert!(!link.cooling());
    link.did_not_start("down".into());
    assert!(link.cooling());
    link.retry_at = Some(Instant::now() - RETRY_AFTER);
    assert!(!link.cooling(), "the wait is over");
    link.broke("it fell over".into());
    assert!(!link.cooling(), "one that worked until now is started again at once");
}

/// What a scripted HTTP server was asked.
pub(crate) struct Asked {
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Value,
}

pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: String,
    pub(crate) delay: Duration,
}

impl Answer {
    pub(crate) fn json(body: Value) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type", "application/json".into())],
            body: body.to_string(),
            delay: Duration::ZERO,
        }
    }

    pub(crate) fn status(status: u16, body: &str) -> Self {
        Self { status, headers: vec![], body: body.into(), delay: Duration::ZERO }
    }
}

/// A server on a local port that answers each POST as `reply` says; returns its URL.
pub(crate) async fn http_server(reply: impl Fn(Asked) -> Answer + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let reply = Arc::new(reply);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let reply = Arc::clone(&reply);
            tokio::spawn(async move {
                let (read, mut write) = split(stream);
                let mut reader = BufReader::new(read);
                let mut headers = HashMap::new();
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                loop {
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    let Some((name, value)) = line.trim_end().split_once(':') else { break };
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                }
                let length: usize = headers.get("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
                let mut body = vec![0; length];
                tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await.unwrap();
                let answer = reply(Asked { headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null) });
                tokio::time::sleep(answer.delay).await;
                let mut out = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    answer.status,
                    answer.body.len()
                );
                for (name, value) in &answer.headers {
                    out.push_str(&format!("{name}: {value}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&answer.body);
                let _ = write.write_all(out.as_bytes()).await;
                let _ = write.shutdown().await;
            });
        }
    });
    url
}

/// The scripted server's answers to MCP: the shared script, over HTTP with a session and a key.
fn mcp_over_http(asked: Asked) -> Answer {
    if asked.headers.get("authorization").map(String::as_str) != Some("Bearer the-key") {
        return Answer::status(401, "no key");
    }
    let method = asked.body["method"].as_str().unwrap_or_default().to_string();
    if method != "initialize" {
        if asked.headers.get("mcp-session-id").map(String::as_str) != Some("session-1") {
            return Answer::status(400, "no session");
        }
        if asked.headers.get("mcp-protocol-version").map(String::as_str) != Some("2025-06-18") {
            return Answer::status(400, "no protocol version");
        }
    }
    let Some(id) = asked.body.get("id") else { return Answer::status(202, "") };
    let mut answer = match standard(&method, &asked.body["params"]) {
        Some(Reply::Result(result)) => Answer::json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
        Some(Reply::Error(code, text)) => {
            Answer::json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } }))
        }
        Some(Reply::Silent) => Answer { delay: Duration::from_secs(5), ..Answer::status(200, "") },
        _ => Answer::status(500, "server fell over, and said so at some length"),
    };
    if method == "initialize" {
        answer.headers.push(("Mcp-Session-Id", "session-1".into()));
    }
    answer
}

#[tokio::test]
async fn http_carries_the_key_and_the_session_and_the_protocol_version() {
    let url = http_server(mcp_over_http).await;
    let client = Client::connect(Http::new(&url, Some("the-key".into()), QUICK)).await.unwrap();
    assert_eq!(client.tools().await.unwrap().len(), 2);
    assert_eq!(
        client.call("explore", json!({ "query": "parse" })).await.unwrap().text,
        "callers of parse\n[image content left out]"
    );
}

#[tokio::test]
async fn http_says_what_the_server_answered_when_it_is_not_a_success() {
    let url = http_server(mcp_over_http).await;
    let refused = Client::connect(Http::new(&url, None, QUICK)).await.err().expect("no key");
    assert!(matches!(&refused, McpError::Http { status: 401, body } if body == "no key"), "{refused:?}");
    let client = Client::connect(Http::new(&url, Some("the-key".into()), QUICK)).await.unwrap();
    let broken = client.call("hangup", json!({})).await.unwrap_err();
    assert!(matches!(&broken, McpError::Http { status: 500, .. }), "{broken:?}");
}

#[tokio::test]
async fn http_gives_up_on_a_server_that_does_not_answer() {
    let url = http_server(mcp_over_http).await;
    let client = Client::connect(Http::new(&url, Some("the-key".into()), QUICK)).await.unwrap();
    let slow = client.call("silent", json!({})).await.unwrap_err();
    assert!(matches!(slow, McpError::Timeout(_)), "{slow:?}");
}

#[tokio::test]
async fn http_reads_an_answer_that_comes_as_an_event_stream_after_other_events() {
    let url = http_server(|asked| {
        let method = asked.body["method"].as_str().unwrap_or_default().to_string();
        let Some(id) = asked.body.get("id").cloned() else { return Answer::status(202, "") };
        if method == "initialize" {
            return Answer::json(json!({ "jsonrpc": "2.0", "id": id, "result": { "protocolVersion": "2025-06-18" } }));
        }
        let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progress": 1 } });
        let answer = json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [{ "name": "explore" }] } });
        Answer {
            status: 200,
            headers: vec![("Content-Type", "text/event-stream".into())],
            body: format!(
                "event: message\r\ndata: {progress}\r\n\r\n: keep-alive\r\n\r\nevent: message\r\ndata: {answer}\r\n\r\n"
            ),
            delay: Duration::ZERO,
        }
    })
    .await;
    let client = Client::connect(Http::new(&url, None, QUICK)).await.unwrap();
    assert_eq!(client.tools().await.unwrap().len(), 1);
}

#[tokio::test]
async fn http_reads_no_more_of_an_answer_than_the_cap() {
    for kind in ["application/json", "text/event-stream"] {
        let url = http_server(move |_| Answer {
            status: 200,
            headers: vec![("Content-Type", kind.into())],
            body: "x".repeat(MESSAGE_CAP + 1),
            delay: Duration::ZERO,
        })
        .await;
        let refused = Client::connect(Http::new(&url, None, Duration::from_secs(60))).await.err().expect("a flood");
        assert!(matches!(&refused, McpError::Protocol(why) if why.contains("too large")), "{kind}: {refused:?}");
    }
}

#[test]
fn a_base_is_http_only_on_this_machine_and_https_anywhere() {
    assert_eq!(checked_base("http://127.0.0.1:37700/"), Ok("http://127.0.0.1:37700".into()));
    assert_eq!(checked_base("http://localhost:3000/mcp"), Ok("http://localhost:3000/mcp".into()));
    assert_eq!(checked_base("http://[::1]:8080"), Ok("http://[::1]:8080".into()));
    assert_eq!(checked_base("https://memory.example/mcp/"), Ok("https://memory.example/mcp".into()));
    let refused = checked_base("http://memory.example/mcp").unwrap_err();
    assert!(refused.contains("not on this machine"), "{refused}");
    assert!(checked_base("ftp://localhost").unwrap_err().contains("not http or https"));
    assert!(checked_base("localhost:3000").unwrap_err().contains("needs http"));
    assert!(checked_base("http:///x").unwrap_err().contains("no host"));
    assert!(checked_base("http://127.0.0.1:99999").unwrap_err().contains("not understood"));
}

#[test]
fn a_base_is_on_the_host_the_request_goes_to() {
    for url in [
        "http://localhost:1@evil.example",
        "http://localhost:1@evil.example/mcp",
        "http://evil.example?@localhost",
        "http://evil.example#@localhost",
        "http://evil.example\\@localhost",
        "http://127.evil.example",
    ] {
        assert!(checked_base(url).unwrap_err().contains("not on this machine"), "{url}");
    }
    assert!(checked_base("http://me:secret@LOCALHOST:3000").is_ok());
}

/// Runs one test of this binary again in a process whose proxy is a port nothing listens on, and
/// where [`CHILD_ENV`] is set. In that process this returns `true`: the test goes on there.
pub(crate) fn behind_a_dead_proxy(test: &str) -> bool {
    if std::env::var_os(CHILD_ENV).is_some() {
        return true;
    }
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args([test, "--exact", "--nocapture"]).env(CHILD_ENV, "1");
    for name in ["NO_PROXY", "no_proxy", "REQUEST_METHOD", "ALL_PROXY", "all_proxy", "http_proxy"] {
        child.env_remove(name);
    }
    let ran = child.env("HTTP_PROXY", "http://127.0.0.1:1").output().unwrap();
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(ran.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&ran.stderr));
    false
}

#[tokio::test]
async fn a_server_on_this_machine_is_not_reached_through_a_proxy() {
    if !behind_a_dead_proxy("mcp::tests::a_server_on_this_machine_is_not_reached_through_a_proxy") {
        return;
    }
    let url = http_server(mcp_over_http).await;
    let client = Client::connect(Http::new(&url, Some("the-key".into()), Duration::from_secs(5))).await.unwrap();
    assert_eq!(client.tools().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_server_on_this_machine_may_redirect_on_it_but_not_away() {
    let real = http_server(mcp_over_http).await;
    let redirect = |to: String| {
        http_server(move |_| Answer { headers: vec![("Location", to.clone())], ..Answer::status(307, "moved") })
    };
    let here = redirect(real).await;
    // The key goes only to the server it is for, so the other one says there was none.
    let moved = Client::connect(Http::new(&here, Some("the-key".into()), QUICK)).await.err();
    assert!(matches!(&moved, Some(McpError::Http { status: 401, .. })), "{moved:?}");
    let away = redirect("http://server.invalid/mcp".into()).await;
    let stopped = Client::connect(Http::new(&away, None, QUICK)).await.err();
    assert!(matches!(&stopped, Some(McpError::Http { status: 307, .. })), "{stopped:?}");
}
