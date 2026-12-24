//! The client and the service, against a language server that lives in the test.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use breacher_contracts::{Diagnostic, Location, Outcome, Position, Range, SandboxAction, Severity};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, duplex, split};
use tokio::task::JoinHandle;

use super::client::{Client, Timeouts};
use super::rpc::{read_message, write_message};
use super::{Files, Lsp, LspConfig, Spawn, Transport};

#[derive(Clone, Copy, Default)]
struct Behavior {
    progress_never_ends: bool,
    die_after_initialize: bool,
    ignore_hover: bool,
    publishes_only_changes: bool,
    reencodes_uris: bool,
    /// Publishes 600 ms after a save, without a version and without saying it is at work.
    late_and_unversioned: bool,
    /// Writes a drive as VS Code's library does: `file:///c%3A/`.
    encodes_drives: bool,
    /// Knows no definitions until it has loaded, which ends 500 ms after the first question.
    loads: bool,
    /// Never gets that far.
    loads_forever: bool,
    /// The check after a file's second save never ends, and there is nothing to hover over.
    checks_forever_once_loaded: bool,
    /// Finds 2,500 references in the file asked about and as many in `src/zzz.rs`.
    many_references: bool,
}

/// The messages a server got, in order.
type Seen = Arc<Mutex<Vec<Value>>>;

fn work(token: &str, kind: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": {"kind": kind}}})
}

fn range(line: u32, from: u32, to: u32) -> Value {
    json!({"start": {"line": line, "character": from}, "end": {"line": line, "character": to}})
}

async fn serve(io: DuplexStream, behavior: Behavior, answered: Arc<AtomicBool>, seen: Seen) {
    let (read, mut write) = split(io);
    let mut read = BufReader::new(read);
    let mut documents: HashMap<String, (String, i64)> = HashMap::new();
    let mut last_sent: HashMap<String, Vec<Value>> = HashMap::new();
    let mut loading = behavior.loads || behavior.loads_forever;
    let mut saves = 0;
    while let Ok(Some(message)) = read_message(&mut read).await {
        seen.lock().unwrap().push(message.clone());
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let uri = params.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("").to_string();
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        match message.get("method").and_then(Value::as_str) {
            None => {
                if message.get("id") == Some(&json!(9000)) {
                    answered.store(true, Ordering::SeqCst);
                }
            }
            Some("initialize") => {
                let _ = write_message(&mut write, &reply(json!({"capabilities": {}}))).await;
                if behavior.die_after_initialize {
                    return;
                }
            }
            Some("initialized") if loading => {
                let _ = write_message(&mut write, &work("load", "begin")).await;
            }
            Some("textDocument/didOpen") => {
                let document = &params["textDocument"];
                let text = document["text"].as_str().unwrap_or("").to_string();
                documents.insert(uri, (text, document["version"].as_i64().unwrap_or(0)));
            }
            Some("textDocument/didChange") => {
                let text = params["contentChanges"][0]["text"].as_str().unwrap_or("").to_string();
                documents.insert(uri, (text, params["textDocument"]["version"].as_i64().unwrap_or(0)));
            }
            Some("textDocument/didSave") => {
                saves += 1;
                let create = json!({"jsonrpc": "2.0", "id": 9000, "method": "window/workDoneProgress/create", "params": {"token": "check"}});
                if behavior.late_and_unversioned {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                } else {
                    let _ = write_message(&mut write, &create).await;
                    let _ = write_message(&mut write, &work("check", "begin")).await;
                }
                if let Some((text, version)) = documents.get(&uri) {
                    let found: Vec<Value> = text
                        .lines()
                        .enumerate()
                        .filter_map(|(line, content)| {
                            let at = content.find("ERROR")?;
                            let from = content[..at].encode_utf16().count() as u32;
                            Some(json!({"range": range(line as u32, from, from + 5), "severity": 1, "code": "E0001", "message": "found ERROR"}))
                        })
                        .collect();
                    let unchanged = behavior.publishes_only_changes && last_sent.get(&uri) == Some(&found);
                    if !unchanged {
                        let mut shown = uri.clone();
                        if behavior.reencodes_uris {
                            shown = shown.replace("%2B", "+");
                        }
                        if behavior.encodes_drives {
                            shown = drive_encoded(&shown);
                        }
                        let mut published = json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": shown, "version": version, "diagnostics": found}});
                        if behavior.late_and_unversioned {
                            published["params"].as_object_mut().unwrap().remove("version");
                        }
                        last_sent.insert(uri.clone(), found);
                        let _ = write_message(&mut write, &published).await;
                    }
                }
                let never_ends = behavior.progress_never_ends || behavior.checks_forever_once_loaded && saves > 1;
                if !never_ends && !behavior.late_and_unversioned {
                    let _ = write_message(&mut write, &work("check", "end")).await;
                }
            }
            Some("textDocument/definition") if loading => {
                let _ = write_message(&mut write, &reply(Value::Null)).await;
                if behavior.loads {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let _ = write_message(&mut write, &work("load", "end")).await;
                    loading = false;
                }
            }
            Some("textDocument/definition") => {
                let uri = if behavior.encodes_drives { drive_encoded(&uri) } else { uri };
                let here = json!({"uri": uri, "range": range(0, 0, 3)});
                let elsewhere = json!({"uri": "file:///elsewhere/lib.rs", "range": range(0, 0, 3)});
                let _ = write_message(&mut write, &reply(json!([here, elsewhere]))).await;
            }
            Some("textDocument/references") if behavior.many_references => {
                let other = uri.replace("lib.rs", "zzz.rs");
                let places: Vec<Value> = [&other, &uri]
                    .into_iter()
                    .flat_map(|uri| (0..2_500).rev().map(move |line| json!({"uri": uri, "range": range(line, 0, 4)})))
                    .collect();
                let _ = write_message(&mut write, &reply(json!(places))).await;
            }
            Some("textDocument/references") => {
                let later = json!({"uri": uri, "range": range(2, 4, 7)});
                let first = json!({"uri": uri, "range": range(0, 0, 3)});
                let _ = write_message(&mut write, &reply(json!([later, first]))).await;
            }
            Some("textDocument/hover") if behavior.checks_forever_once_loaded => {
                let _ = write_message(&mut write, &reply(Value::Null)).await;
            }
            Some("textDocument/hover") if !behavior.ignore_hover => {
                let hover = json!({"contents": {"kind": "markdown", "value": "fn demo()"}});
                let _ = write_message(&mut write, &reply(hover)).await;
            }
            Some(_) if id.is_some() && !behavior.ignore_hover => {
                let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown"}});
                let _ = write_message(&mut write, &error).await;
            }
            Some(_) => {}
        }
    }
}

fn drive_encoded(uri: &str) -> String {
    match uri.strip_prefix("file:///").and_then(|rest| rest.split_once(":/")) {
        Some((drive, rest)) if drive.len() == 1 => format!("file:///{}%3A/{rest}", drive.to_ascii_lowercase()),
        _ => uri.to_string(),
    }
}

struct EndsWithServer(JoinHandle<()>);

impl Drop for EndsWithServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct FakeSpawn {
    behavior: Behavior,
    installed: bool,
    /// The programs that are installed and can't be started.
    broken: &'static [&'static str],
    spawned: Arc<AtomicUsize>,
    answered: Arc<AtomicBool>,
    seen: Seen,
}

#[async_trait]
impl Spawn for FakeSpawn {
    fn installed(&self, _program: &str) -> bool {
        self.installed
    }

    async fn spawn(&self, command: &[String]) -> Result<Transport, String> {
        if self.broken.contains(&command[0].as_str()) {
            return Err("it is broken".into());
        }
        self.spawned.fetch_add(1, Ordering::SeqCst);
        let (ours, theirs) = duplex(1 << 20);
        let task = tokio::spawn(serve(theirs, self.behavior, Arc::clone(&self.answered), Arc::clone(&self.seen)));
        let (reader, writer) = split(ours);
        Ok(Transport { reader: Box::new(reader), writer: Box::new(writer), guard: Box::new(EndsWithServer(task)) })
    }
}

/// Files in memory, and the paths read so far.
#[derive(Default)]
struct MemFiles(Mutex<HashMap<String, String>>, Mutex<Vec<String>>);

impl MemFiles {
    fn set(&self, path: &str, text: &str) {
        self.0.lock().unwrap().insert(path.to_string(), text.to_string());
    }
}

#[async_trait]
impl Files for MemFiles {
    async fn read(&self, path: &str) -> Result<String, String> {
        if path.starts_with('/') || path.split('/').any(|part| part == "..") {
            return Err(format!("`{path}` is outside the workspace"));
        }
        let key = path.trim_start_matches("./");
        self.1.lock().unwrap().push(key.to_string());
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| format!("no such file: {path}"))
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("breacher+lsp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    _scratch: Scratch,
    lsp: Lsp,
    files: MemFiles,
    spawned: Arc<AtomicUsize>,
    answered: Arc<AtomicBool>,
    seen: Seen,
}

fn config() -> LspConfig {
    LspConfig {
        start_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        settle_timeout: Duration::from_secs(10),
        ..LspConfig::default()
    }
}

fn fixture(behavior: Behavior, installed: bool, config: LspConfig, has_project: bool) -> Fixture {
    let scratch = Scratch::new();
    if has_project {
        std::fs::write(scratch.0.join("Cargo.toml"), "[package]\n").unwrap();
    }
    let root = scratch.0.clone();
    fixture_at(scratch, root, behavior, installed, config, &[])
}

fn fixture_at(
    scratch: Scratch,
    root: PathBuf,
    behavior: Behavior,
    installed: bool,
    config: LspConfig,
    broken: &'static [&'static str],
) -> Fixture {
    let spawned = Arc::new(AtomicUsize::new(0));
    let answered = Arc::new(AtomicBool::new(false));
    let seen = Seen::default();
    let spawner = FakeSpawn {
        behavior,
        installed,
        broken,
        spawned: Arc::clone(&spawned),
        answered: Arc::clone(&answered),
        seen: Arc::clone(&seen),
    };
    let lsp = Lsp::new(root, config, Box::new(spawner));
    let files = MemFiles::default();
    files.set("src/lib.rs", "fn demo() {}\nlet s = 1;\ndemo();\n");
    Fixture { _scratch: scratch, lsp, files, spawned, answered, seen }
}

impl Fixture {
    async fn run(&self, action: SandboxAction) -> Outcome {
        self.lsp.run(&action, &self.files).await.0
    }

    async fn diagnostics(&self, path: &str) -> Outcome {
        self.run(SandboxAction::Diagnostics { paths: vec![path.into()] }).await
    }

    fn spawned(&self) -> usize {
        self.spawned.load(Ordering::SeqCst)
    }

    /// The parameters of the messages of one kind the server got, in order.
    fn seen(&self, method: &str) -> Vec<Value> {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|message| message["method"] == method).map(|message| message["params"].clone()).collect()
    }
}

fn at(line: u32, column: u32) -> Position {
    Position { line, column }
}

#[tokio::test]
async fn diagnostics_come_back_in_the_agents_positions() {
    let f = fixture(Behavior::default(), true, config(), true);
    f.files.set("src/lib.rs", "let s = \"🦀\"; ERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("./src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(settled);
    assert_eq!(
        diagnostics,
        vec![Diagnostic {
            path: "src/lib.rs".into(),
            range: Range { start: at(1, 14), end: at(1, 19) },
            severity: Severity::Error,
            message: "found ERROR".into(),
            code: Some("E0001".into()),
        }]
    );
    assert!(f.answered.load(Ordering::SeqCst), "the server's own requests are answered");
}

#[tokio::test]
async fn a_changed_file_is_asked_again_and_a_clean_one_is_clean() {
    let f = fixture(Behavior::default(), true, config(), true);
    let clean = f.diagnostics("src/lib.rs").await;
    assert_eq!(clean, Outcome::Diagnostics { diagnostics: vec![], settled: true });
    f.files.set("src/lib.rs", "fn demo() {}\nERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(settled);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].range.start, at(2, 1));
    f.files.set("src/lib.rs", "fn demo() {}\n");
    assert_eq!(f.diagnostics("src/lib.rs").await, Outcome::Diagnostics { diagnostics: vec![], settled: true });
    assert_eq!(f.spawned(), 1, "one server for the language, kept");
}

#[tokio::test]
async fn a_server_that_spells_the_uri_differently_is_still_heard() {
    let f = fixture(Behavior { reencodes_uris: true, ..Behavior::default() }, true, config(), true);
    f.files.set("src/lib.rs", "ERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(settled);
    assert_eq!(diagnostics.len(), 1, "a workspace path with a + in it must not make the answer empty");
}

#[tokio::test]
async fn a_server_that_only_publishes_changes_settles_on_a_clean_edit_of_a_clean_file() {
    let f = fixture(Behavior { publishes_only_changes: true, ..Behavior::default() }, true, config(), true);
    assert_eq!(f.diagnostics("src/lib.rs").await, Outcome::Diagnostics { diagnostics: vec![], settled: true });
    f.files.set("src/lib.rs", "fn demo() {}\nlet t = 2;\n");
    let again = tokio::time::timeout(Duration::from_secs(5), f.diagnostics("src/lib.rs"))
        .await
        .expect("a clean answer comes well before the settle limit");
    assert_eq!(again, Outcome::Diagnostics { diagnostics: vec![], settled: true });
}

#[tokio::test]
async fn work_that_never_ends_is_reported_as_not_settled() {
    let slow = LspConfig { settle_timeout: Duration::from_millis(700), ..config() };
    let f = fixture(Behavior { progress_never_ends: true, ..Behavior::default() }, true, slow, true);
    f.files.set("src/lib.rs", "ERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(!settled, "a server still working must not look finished");
    assert_eq!(diagnostics.len(), 1, "what it had published so far is still reported");
}

#[tokio::test]
async fn definition_references_and_hover_answer_in_workspace_paths() {
    let f = fixture(Behavior::default(), true, config(), true);
    let definition = f.run(SandboxAction::Definition { path: "src/lib.rs".into(), position: at(1, 1) }).await;
    let here = |start: Position, end: Position| Location { path: "src/lib.rs".into(), range: Range { start, end } };
    assert_eq!(
        definition,
        Outcome::Locations { locations: vec![here(at(1, 1), at(1, 4))] },
        "a place outside the workspace is left out"
    );
    let references = f
        .run(SandboxAction::References { path: "src/lib.rs".into(), position: at(1, 4), include_declaration: true })
        .await;
    assert_eq!(
        references,
        Outcome::Locations { locations: vec![here(at(1, 1), at(1, 4)), here(at(3, 5), at(3, 8))] },
        "ordered by position"
    );
    let hover = f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(3, 1) }).await;
    assert_eq!(hover, Outcome::Hover { text: Some("fn demo()".into()) });
}

#[tokio::test]
async fn no_server_to_ask_is_an_answer_not_an_error() {
    let f = fixture(Behavior::default(), true, config(), true);
    f.files.set("README.md", "# hi\n");
    let Outcome::NoLanguageServer { why } = f.diagnostics("README.md").await else { panic!("expected no server") };
    assert!(why.contains("README.md"), "{why}");

    let no_project = fixture(Behavior::default(), true, config(), false);
    let Outcome::NoLanguageServer { why } = no_project.diagnostics("src/lib.rs").await else {
        panic!("expected no server")
    };
    assert!(why.contains("Cargo.toml"), "{why}");

    let not_installed = fixture(Behavior::default(), false, config(), true);
    let Outcome::NoLanguageServer { why } = not_installed.diagnostics("src/lib.rs").await else {
        panic!("expected no server")
    };
    assert!(why.contains("rust-analyzer"), "{why}");
    assert_eq!(f.spawned() + no_project.spawned() + not_installed.spawned(), 0, "nothing was started");
}

#[tokio::test]
async fn bad_arguments_are_refused_before_any_server_starts() {
    let f = fixture(Behavior::default(), true, config(), true);
    let refused = [
        SandboxAction::Diagnostics { paths: vec![] },
        SandboxAction::Diagnostics { paths: vec!["../outside.rs".into()] },
        SandboxAction::Diagnostics { paths: vec!["src/missing.rs".into()] },
        SandboxAction::Definition { path: "src/lib.rs".into(), position: at(0, 1) },
        SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 0) },
        SandboxAction::Hover { path: "/etc/passwd".into(), position: at(1, 1) },
        SandboxAction::Hover { path: "src/lib.rs".into(), position: at(99, 1) },
    ];
    for action in refused {
        let outcome = f.run(action.clone()).await;
        assert!(matches!(outcome, Outcome::Failed { .. }), "{action:?} must be refused, got {outcome:?}");
    }
    assert_eq!(f.spawned(), 1, "only the last one, a line past the end, needed a server to be read at all");
}

#[tokio::test]
async fn a_request_that_gets_no_answer_fails_in_time() {
    let impatient = LspConfig { request_timeout: Duration::from_millis(300), ..config() };
    let f = fixture(Behavior { ignore_hover: true, ..Behavior::default() }, true, impatient, true);
    let Outcome::Failed { message } =
        f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 1) }).await
    else {
        panic!("expected a failure")
    };
    assert!(message.contains("no answer"), "{message}");
}

#[tokio::test]
async fn a_server_that_keeps_dying_is_given_up_on_until_reset() {
    let f = fixture(Behavior { die_after_initialize: true, ..Behavior::default() }, true, config(), true);
    let mut last = None;
    for _ in 0..6 {
        last = Some(f.diagnostics("src/lib.rs").await);
    }
    let Some(Outcome::NoLanguageServer { why }) = last else { panic!("expected no server, got {last:?}") };
    assert!(why.contains("not started again"), "{why}");
    assert_eq!(f.spawned(), 3, "the first start and two restarts, then no more");
    f.lsp.stop().await;
    let _ = f.diagnostics("src/lib.rs").await;
    assert_eq!(f.spawned(), 4, "a reset forgets that it died");
}

#[tokio::test]
async fn a_server_that_is_slow_and_says_nothing_is_not_read_as_clean() {
    let f = fixture(Behavior { late_and_unversioned: true, ..Behavior::default() }, true, config(), true);
    for (text, errors) in [("ERROR\n", 1), ("fn demo() {}\n", 0), ("ERROR\nERROR\n", 2)] {
        f.files.set("src/lib.rs", text);
        let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
            panic!("expected diagnostics")
        };
        assert!(settled);
        assert_eq!(diagnostics.len(), errors, "for {text:?}: neither nothing yet nor the list before the change");
    }
    let asked = Instant::now();
    f.diagnostics("src/lib.rs").await;
    assert!(asked.elapsed() < Duration::from_millis(900), "a file that didn't change isn't waited for again");
}

#[tokio::test]
async fn open_documents_follow_the_disk_before_another_file_is_asked_about() {
    let f = fixture(Behavior::default(), true, config(), true);
    f.files.set("src/a.rs", "fn old() {}\n");
    f.files.set("src/gone.rs", "fn gone() {}\n");
    f.diagnostics("src/a.rs").await;
    f.diagnostics("src/gone.rs").await;
    // What a command, an undo or the user's editor does.
    f.files.set("src/a.rs", "fn new() {}\n");
    f.files.0.lock().unwrap().remove("src/gone.rs");
    f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 1) }).await;

    let methods: Vec<Value> = f.seen.lock().unwrap().iter().map(|message| message["method"].clone()).collect();
    let place = |method: &str| methods.iter().position(|m| m == method).unwrap_or_else(|| panic!("no {method}"));
    assert!(place("textDocument/didChange") < place("textDocument/hover"), "{methods:?}");
    assert!(place("textDocument/didClose") < place("textDocument/hover"), "{methods:?}");
    let changes = f.seen("textDocument/didChange");
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert!(changes[0]["textDocument"]["uri"].as_str().unwrap().ends_with("/src/a.rs"), "{changes:?}");
    assert_eq!(changes[0]["contentChanges"][0]["text"], "fn new() {}\n");
    let closed = f.seen("textDocument/didClose");
    assert_eq!(closed.len(), 1, "{closed:?}");
    assert!(closed[0]["textDocument"]["uri"].as_str().unwrap().ends_with("/src/gone.rs"), "{closed:?}");
}

#[tokio::test]
async fn the_documents_not_asked_about_for_longest_are_closed() {
    let f = fixture(Behavior::default(), true, config(), true);
    for n in 0..70 {
        let path = format!("src/f{n}.rs");
        f.files.set(&path, "fn f() {}\n");
        f.run(SandboxAction::Hover { path, position: at(1, 1) }).await;
    }
    let closed: Vec<String> = f
        .seen("textDocument/didClose")
        .iter()
        .map(|params| params["textDocument"]["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_string())
        .collect();
    assert_eq!(closed, ["f0.rs", "f1.rs", "f2.rs", "f3.rs", "f4.rs"]);
}

#[tokio::test]
async fn an_empty_answer_from_a_server_still_loading_is_asked_again() {
    let f = fixture(Behavior { loads: true, ..Behavior::default() }, true, config(), true);
    let definition = SandboxAction::Definition { path: "src/lib.rs".into(), position: at(1, 1) };
    let Outcome::Locations { locations } = f.run(definition).await else { panic!("expected locations") };
    assert_eq!(locations.len(), 1, "the answer it gives once it has loaded");
}

/// Every edit starts a check, which may take minutes in a big project.
#[tokio::test]
async fn an_empty_answer_does_not_wait_for_a_check_once_the_server_has_loaded() {
    let f = fixture(Behavior { checks_forever_once_loaded: true, ..Behavior::default() }, true, config(), true);
    f.diagnostics("src/lib.rs").await;
    f.files.set("src/lib.rs", "fn demo() {}\nlet t = 2;\n");
    let started = Instant::now();
    let hover = f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 1) }).await;
    assert_eq!(hover, Outcome::Hover { text: None });
    assert!(started.elapsed() < Duration::from_secs(5), "it waited {:?} for the check", started.elapsed());
}

#[tokio::test]
async fn a_server_that_does_not_finish_loading_is_not_said_to_have_found_nothing() {
    let slow = LspConfig { settle_timeout: Duration::from_millis(700), ..config() };
    let f = fixture(Behavior { loads_forever: true, ..Behavior::default() }, true, slow, true);
    let definition = SandboxAction::Definition { path: "src/lib.rs".into(), position: at(1, 1) };
    let Outcome::Failed { message } = f.run(definition).await else { panic!("expected a failure") };
    assert!(message.contains("still loading"), "{message}");
    let hover = f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 1) }).await;
    assert_eq!(hover, Outcome::Hover { text: Some("fn demo()".into()) }, "what it does know is passed on");
}

#[tokio::test]
async fn references_past_the_cap_are_neither_read_nor_converted() {
    let f = fixture(Behavior { many_references: true, ..Behavior::default() }, true, config(), true);
    f.files.set("src/lib.rs", &"demo();\n".repeat(3_000));
    f.files.set("src/zzz.rs", &"demo();\n".repeat(3_000));
    let references =
        SandboxAction::References { path: "src/lib.rs".into(), position: at(1, 1), include_declaration: true };
    let (outcome, truncated) = f.lsp.run(&references, &f.files).await;
    let Outcome::Locations { locations } = outcome else { panic!("expected locations, got {outcome:?}") };
    assert!(truncated);
    let lines: Vec<u32> = locations.iter().map(|place| place.range.start.line).collect();
    assert_eq!(lines, (1..=100).collect::<Vec<u32>>());
    assert!(locations.iter().all(|place| place.path == "src/lib.rs"));
    assert!(!f.files.1.lock().unwrap().contains(&"src/zzz.rs".to_string()), "a file with none of them isn't read");
}

/// Regression: "This directory" hands over a canonical root, which on Windows starts with `\\?\`. A
/// URI made from that names no file to a server, whose silence then read as "no diagnostics".
#[tokio::test]
async fn a_canonical_root_gives_uris_a_server_can_read_and_answer_in() {
    let scratch = Scratch::new();
    std::fs::write(scratch.0.join("Cargo.toml"), "[package]\n").unwrap();
    let root = scratch.0.canonicalize().unwrap();
    let behavior = Behavior { encodes_drives: true, ..Behavior::default() };
    let f = fixture_at(scratch, root, behavior, true, config(), &[]);
    f.files.set("src/lib.rs", "ERROR\n");
    let Outcome::Diagnostics { diagnostics, .. } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert_eq!(diagnostics.len(), 1);
    let definition = SandboxAction::Definition { path: "src/lib.rs".into(), position: at(1, 1) };
    let Outcome::Locations { locations } = f.run(definition).await else { panic!("expected locations") };
    assert_eq!(locations.len(), 1);
    let root = f.seen("initialize")[0]["rootUri"].as_str().unwrap().to_string();
    let document = f.seen("textDocument/didOpen")[0]["textDocument"]["uri"].as_str().unwrap().to_string();
    for uri in [root, document] {
        let path = uri.strip_prefix("file:///").unwrap_or_else(|| panic!("{uri}"));
        assert!(!path.starts_with('/') && !uri.contains("%3F"), "{uri}");
        assert!(cfg!(not(windows)) || path[1..].starts_with(":/"), "{uri}");
    }
}

#[tokio::test]
async fn a_server_that_can_not_be_started_is_never_said_to_have_stopped() {
    let scratch = Scratch::new();
    std::fs::write(scratch.0.join("Cargo.toml"), "[package]\n").unwrap();
    let root = scratch.0.clone();
    let f = fixture_at(scratch, root, Behavior::default(), true, config(), &["rust-analyzer"]);
    for _ in 0..5 {
        let Outcome::NoLanguageServer { why } = f.diagnostics("src/lib.rs").await else { panic!("expected no server") };
        assert_eq!(why, "rust-analyzer could not be started: it is broken");
    }
}

#[tokio::test]
async fn the_next_server_is_tried_when_the_first_can_not_be_started() {
    let scratch = Scratch::new();
    std::fs::write(scratch.0.join("pyproject.toml"), "").unwrap();
    let root = scratch.0.clone();
    let f = fixture_at(scratch, root, Behavior::default(), true, config(), &["pyright-langserver"]);
    f.files.set("demo.py", "ERROR\n");
    let Outcome::Diagnostics { diagnostics, .. } = f.diagnostics("demo.py").await else {
        panic!("expected diagnostics")
    };
    assert_eq!(diagnostics.len(), 1, "from pylsp");
}

/// A client whose server has answered `initialize` and reads nothing more until told to; the pipe
/// between them holds 1 KiB.
async fn stalled(request: Duration) -> (Client, BufReader<tokio::io::ReadHalf<DuplexStream>>, impl Sized) {
    let (ours, theirs) = duplex(1024);
    let (reader, writer) = split(ours);
    let (theirs, mut write) = split(theirs);
    let mut theirs = BufReader::new(theirs);
    let limit = Duration::from_secs(5);
    let timeouts = Timeouts { start: limit, request, quiet: limit, stale: limit };
    let server = async {
        let message = read_message(&mut theirs).await.unwrap().unwrap();
        write_message(&mut write, &json!({"jsonrpc": "2.0", "id": message["id"], "result": {}})).await.unwrap();
    };
    let (client, ()) = tokio::join!(Client::start(Box::new(reader), Box::new(writer), "file:///w", timeouts), server);
    (client.unwrap(), theirs, write)
}

#[tokio::test]
async fn a_caller_that_goes_away_never_cuts_a_message_in_two() {
    let (client, mut server, _write) = stalled(Duration::from_secs(5)).await;
    let text = "x".repeat(64 * 1024);
    let version = client.sync("file:///w/a.rs", "a.rs", "rust", &text).unwrap();
    let asked = client.diagnostics("file:///w/a.rs", version, Instant::now() + Duration::from_secs(5));
    assert!(tokio::time::timeout(Duration::from_millis(50), asked).await.is_err(), "the caller gives up");
    assert_eq!(client.sync("file:///w/a.rs", "a.rs", "rust", &text), Ok(version), "the same text isn't sent twice");
    client.sync("file:///w/a.rs", "a.rs", "rust", "last").unwrap();
    let mut held = String::new();
    while held != "last" {
        let message = read_message(&mut server).await.expect("every frame is whole").expect("the server's input");
        match message["method"].as_str().unwrap() {
            "textDocument/didOpen" => held = message["params"]["textDocument"]["text"].as_str().unwrap().to_string(),
            "textDocument/didChange" => {
                assert_eq!(held, text, "the whole first text came before");
                held = message["params"]["contentChanges"][0]["text"].as_str().unwrap().to_string();
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn a_server_that_takes_no_input_is_given_up_on() {
    let (client, _server, _write) = stalled(Duration::from_millis(200)).await;
    client.sync("file:///w/a.rs", "a.rs", "rust", &"x".repeat(64 * 1024)).unwrap();
    let limit = Instant::now() + Duration::from_secs(5);
    while client.is_alive() {
        assert!(Instant::now() < limit, "the write must not wait for ever");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let why = client.sync("file:///w/a.rs", "a.rs", "rust", "more").unwrap_err();
    assert!(why.contains("took no input"), "{why}");
}
