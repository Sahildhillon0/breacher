//! Tests against a stand-in worker and fixture folders, never a real claude-mem.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use breacher_contracts::conformance::knowledge::run;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Outcome, SourceId, SourceStatus, WorkspaceInfo,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A throwaway folder, removed when the test ends.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "breacher-claude-mem-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, text: &str) {
        fs::write(self.0.join(rel), text).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
    let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
    move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| OsString::from(v))
}

fn workspace(name: &str) -> WorkspaceInfo {
    WorkspaceInfo { name: name.into(), root: PathBuf::from("/nowhere") }
}

/// A stand-in for claude-mem's worker: it answers by path prefix and keeps every request.
struct Worker {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Worker {
    fn requests(&self) -> String {
        self.seen.lock().unwrap().join("\n")
    }
}

async fn worker(replies: Vec<(&str, Value)>) -> Worker {
    worker_failing(replies, Vec::new()).await
}

/// A worker that answers its first requests with these HTTP statuses.
async fn worker_failing(replies: Vec<(&str, Value)>, statuses: Vec<u16>) -> Worker {
    let replies: Vec<(String, String)> =
        replies.into_iter().map(|(prefix, body)| (prefix.to_string(), body.to_string())).collect();
    let statuses = Arc::new(Mutex::new(statuses.into_iter()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let requests = requests.clone();
            let replies = replies.clone();
            let statuses = statuses.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                let first = request.lines().next().unwrap_or("").to_string();
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                requests.lock().unwrap().push(request);
                let body = replies
                    .iter()
                    .find(|(prefix, _)| path.starts_with(prefix.as_str()))
                    .map(|(_, body)| body.clone())
                    .unwrap_or_else(|| "{}".into());
                let status = statuses.lock().unwrap().next().unwrap_or(200);
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    Worker { base, seen }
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

fn source(data: &Folder, worker: &Worker) -> ClaudeMem {
    ClaudeMem::at(data.path().to_path_buf(), worker.base.clone())
}

async fn call(source: &ClaudeMem, tool: &str, args: Value) -> String {
    let seen = source.call(ActionId::new("a"), &SourceId::new(ID), tool, args).await.unwrap();
    match seen.outcome {
        Outcome::Text { content } => content,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_machine_without_claude_mem_is_missing_and_offers_nothing() {
    let source = ClaudeMem::from_env(Platform::Linux, &env(&[("HOME", "/nowhere-that-exists")]));
    assert_eq!(source.sources().await[0].status, SourceStatus::Missing);
    assert!(source.tools().await.is_empty());
    let id = SourceId::new(ID);
    let err = source.call(ActionId::new("a"), &id, "search", json!({ "query": "x" })).await.unwrap_err();
    assert_eq!(err, KnowledgeError::SourceUnavailable(id));
    assert!(source.primer(&workspace("w")).await.unwrap().sections.is_empty());
}

#[tokio::test]
async fn the_worker_address_comes_from_the_url_then_host_and_port_then_settings() {
    let data = Folder::new();
    let dir = data.path().to_str().unwrap().to_string();
    let find = |vars: &[(&str, &str)]| {
        let mut all = vec![("CLAUDE_MEM_DATA_DIR", dir.as_str())];
        all.extend_from_slice(vars);
        ClaudeMem::from_env(Platform::Linux, &env(&all))
    };

    let source = find(&[("CLAUDE_MEM_WORKER_URL", "https://memory.example/")]);
    assert_eq!(source.base.as_deref(), Some("https://memory.example"));

    let source = find(&[("CLAUDE_MEM_WORKER_PORT", "39123")]);
    assert_eq!(source.base.as_deref(), Some("http://127.0.0.1:39123"));

    data.write("settings.json", &json!({ "CLAUDE_MEM_WORKER_PORT": "38000" }).to_string());
    let source = find(&[]);
    assert_eq!(source.base.as_deref(), Some("http://127.0.0.1:38000"));
    let source = find(&[("CLAUDE_MEM_WORKER_PORT", "39123")]);
    assert_eq!(source.base.as_deref(), Some("http://127.0.0.1:39123"), "the environment wins");

    fs::remove_file(data.path().join("settings.json")).unwrap();
    assert_eq!(find(&[]).base.as_deref(), Some("http://127.0.0.1:37700"), "the default port");

    data.write("settings.json", "{ not json");
    assert!(matches!(find(&[]).status(), SourceStatus::Error(why) if why.contains("aren't understood")));
}

#[test]
fn plain_http_to_another_machine_is_refused() {
    let data = Folder::new();
    let dir = data.path().to_str().unwrap().to_string();
    let source = ClaudeMem::from_env(
        Platform::Linux,
        &env(&[("CLAUDE_MEM_DATA_DIR", &dir), ("CLAUDE_MEM_WORKER_URL", "http://memory.example")]),
    );
    assert!(matches!(source.status(), SourceStatus::Error(why) if why.contains("not on this machine")));
}

#[tokio::test]
async fn claude_mem_offers_its_three_tools() {
    let data = Folder::new();
    let worker = worker(Vec::new()).await;
    let tools = source(&data, &worker).tools().await;
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["search", "timeline", "get_observations"]);
    assert!(tools.iter().all(|tool| tool.source == SourceId::new(ID) && !tool.mutating));
}

#[tokio::test]
async fn search_asks_the_worker_with_the_filters() {
    let data = Folder::new();
    // The worker sends its table as MCP text, not as JSON rows.
    let table = "# Search results\n\n| ID | Title |\n| 1 | Auth fix |";
    let worker = worker(vec![("/api/search", json!({ "content": [{ "type": "text", "text": table }] }))]).await;
    let source = source(&data, &worker);
    let answer =
        call(&source, "search", json!({ "query": "auth", "type": "observations", "limit": 5, "project": "breacher" }))
            .await;
    assert!(answer.contains("Auth fix"), "{answer}");
    assert!(!answer.contains("\\n"), "the table is shown as text, not escaped JSON: {answer}");
    let seen = worker.requests();
    assert!(seen.contains("GET /api/search?"), "{seen}");
    for part in ["query=auth", "type=observations", "limit=5", "project=breacher"] {
        assert!(seen.contains(part), "{part} in {seen}");
    }
}

#[tokio::test]
async fn timeline_finds_an_anchor_from_a_query() {
    let data = Folder::new();
    let worker = worker(vec![
        ("/api/search", json!({ "observations": [{ "id": 42 }] })),
        ("/api/timeline", json!([{ "type": "observation", "id": 42 }])),
    ])
    .await;
    let source = source(&data, &worker);
    let answer = call(&source, "timeline", json!({ "query": "auth", "depth_before": 2 })).await;
    assert!(answer.contains("\"id\": 42"), "{answer}");
    let seen = worker.requests();
    assert!(seen.contains("GET /api/search?"), "it looks the anchor up: {seen}");
    assert!(seen.contains("format=json"), "the id is only in the JSON answer: {seen}");
    assert!(seen.contains("GET /api/timeline?anchor=42&depth_before=2"), "{seen}");
}

#[tokio::test]
async fn get_observations_batches_the_ids() {
    let data = Folder::new();
    let worker = worker(vec![("/api/observations/batch", json!([{ "id": 7, "title": "Seven" }]))]).await;
    let source = source(&data, &worker);
    let answer = call(&source, "get_observations", json!({ "ids": [7, 8] })).await;
    assert!(answer.contains("Seven"), "{answer}");
    let seen = worker.requests();
    assert!(seen.contains("POST /api/observations/batch"), "{seen}");
    assert!(seen.contains("\"ids\":[7,8]"), "{seen}");
}

#[tokio::test]
async fn the_primer_is_the_projects_recent_context() {
    let data = Folder::new();
    // The worker's /api/context/recent sends MCP text, not `summaries`/`observations` rows.
    let text = "# Recent Session Context\n\n## Earlier fix\n\nDid X";
    let worker = worker(vec![("/api/context/recent", json!({ "content": [{ "type": "text", "text": text }] }))]).await;
    let source = source(&data, &worker);
    let primer = source.primer(&workspace("breacher")).await.unwrap();
    assert_eq!(primer.sections.len(), 1);
    assert_eq!(primer.sections[0].title, "Recent memory for breacher");
    assert!(primer.sections[0].body.contains("Earlier fix"), "{:?}", primer.sections[0]);
    assert!(primer.sections[0].body.contains("Did X"));
    assert!(worker.requests().contains("GET /api/context/recent?project=breacher&limit=3"), "{}", worker.requests());
}

#[tokio::test]
async fn a_session_is_saved_as_one_note() {
    let data = Folder::new();
    let worker = worker(vec![("/api/memory/save", json!({ "success": true, "id": 7 }))]).await;
    let source = source(&data, &worker).with_project("breacher");
    let entry = KnowledgeEntry { title: "Fix parser".into(), body: "Did the thing.".into(), tags: vec!["rust".into()] };
    let seen = source.record(ActionId::new("a"), &SourceId::new(ID), entry).await.unwrap();
    match seen.outcome {
        Outcome::Recorded { location } => assert_eq!(location.as_deref(), Some("claude-mem #7")),
        other => panic!("{other:?}"),
    }
    let requests = worker.requests();
    assert!(requests.contains("POST /api/memory/save"), "{requests}");
    assert!(requests.contains("\"text\":\"Did the thing.\""), "{requests}");
    assert!(requests.contains("\"title\":\"Fix parser\""), "{requests}");
    assert!(requests.contains("\"project\":\"breacher\""), "{requests}");
}

#[tokio::test]
async fn a_worker_that_isnt_running_is_an_error_that_says_why() {
    let data = Folder::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let source = ClaudeMem::at(data.path().to_path_buf(), format!("http://127.0.0.1:{port}"));
    let err = source.call(ActionId::new("a"), &SourceId::new(ID), "search", json!({})).await.unwrap_err();
    assert!(matches!(&err, KnowledgeError::Other(why) if why.contains("can't be reached")), "{err:?}");
    assert!(matches!(source.sources().await[0].status, SourceStatus::Error(_)));
}

#[tokio::test]
async fn a_worker_found_down_by_the_primer_shows_in_the_status() {
    let data = Folder::new();
    let worker = worker_failing(Vec::new(), vec![503]).await;
    let sources = crate::Sources::new(vec![Arc::new(source(&data, &worker)), Arc::new(crate::fake::FakeKnowledge)]);
    assert_eq!(sources.sources().await[0].status, SourceStatus::Ready, "nothing has asked it yet");
    let primer = sources.primer(&workspace("breacher")).await.unwrap();
    assert_eq!(primer.sections[0].title, "Not loaded: mem");
    let status = sources.sources().await[0].status.clone();
    assert!(matches!(&status, SourceStatus::Error(why) if why.contains("503")), "{status:?}");
}

/// Ends the wait after a failure.
fn wait_is_over(source: &ClaudeMem) {
    source.failed.lock().unwrap().as_mut().expect("a failure").retry_at = Instant::now();
}

#[tokio::test]
async fn a_worker_that_failed_is_tried_again_after_a_while() {
    let data = Folder::new();
    let worker = worker_failing(Vec::new(), vec![500, 503]).await;
    let source = source(&data, &worker).with_project("breacher");
    let id = SourceId::new(ID);
    source.call(ActionId::new("a"), &id, "search", json!({ "query": "x" })).await.unwrap_err();
    assert!(source.tools().await.is_empty());
    assert_eq!(worker.seen.lock().unwrap().len(), 1, "it is left alone for now");

    wait_is_over(&source);
    assert!(source.tools().await.is_empty(), "still failing");
    assert!(matches!(source.status(), SourceStatus::Error(why) if why.contains("503")));
    assert!(source.tools().await.is_empty());
    assert_eq!(worker.seen.lock().unwrap().len(), 2, "and the wait starts over");

    wait_is_over(&source);
    assert_eq!(source.tools().await.len(), 3, "it is back");
    assert_eq!(source.status(), SourceStatus::Ready);
    assert!(worker.requests().contains("GET /api/context/recent?limit=1&project=breacher"), "{}", worker.requests());
}

#[tokio::test]
async fn a_request_the_worker_refuses_is_not_the_workers_failure() {
    let data = Folder::new();
    let worker = worker_failing(Vec::new(), vec![400, 404]).await;
    let source = source(&data, &worker);
    let args = json!({ "query": "x", "dateStart": "yesterday" });
    let err = source.call(ActionId::new("a"), &SourceId::new(ID), "search", args).await.unwrap_err();
    assert!(matches!(&err, KnowledgeError::Other(why) if why.contains("HTTP 400")), "{err:?}");
    assert_eq!(source.tools().await.len(), 3);
    // Breacher's own question is a fair one: what refuses it isn't a worker that can be used.
    source.primer(&workspace("w")).await.unwrap_err();
    assert!(source.tools().await.is_empty());
}

#[tokio::test]
async fn the_worker_is_not_reached_through_a_proxy() {
    if !crate::mcp::tests::behind_a_dead_proxy("claude_mem::tests::the_worker_is_not_reached_through_a_proxy") {
        return;
    }
    let data = Folder::new();
    let worker = worker(vec![("/api/search", json!({ "found": 1 }))]).await;
    assert!(call(&source(&data, &worker), "search", json!({ "query": "x" })).await.contains("found"));
}

#[tokio::test]
async fn an_answer_too_long_is_cut_with_a_note() {
    let data = Folder::new();
    let worker =
        worker(vec![("/api/search", json!({ "observations": [{ "id": 1, "title": "x".repeat(40_000) }] }))]).await;
    let answer = call(&source(&data, &worker), "search", json!({ "query": "x" })).await;
    assert!(answer.ends_with("[cut at 32 KiB]"), "{}", &answer[answer.len().saturating_sub(40)..]);
}

#[tokio::test]
async fn the_source_conforms() {
    let data = Folder::new();
    let worker = worker(Vec::new()).await;
    run(&source(&data, &worker)).await;
}
