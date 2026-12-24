//! A language-server client over a pair of pipes: start-up, documents, requests, and the
//! wait for diagnostics to settle.
//!
//! A server publishes diagnostics whenever it likes, and rust-analyzer does so in two stages
//! (its own analysis, then `cargo check`, which reports its progress). So diagnostics are
//! settled when the server reports no work in progress, has published or reported nothing for a
//! quiet moment, and has either answered the last change or had time to. The answer says when that
//! didn't happen in time instead of guessing.
//!
//! Messages go out through a queue that one task writes: a caller that is dropped half way (an
//! interrupt, a time limit) can't cut a message in two.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::{rpc, uri};

/// The messages waiting to be written, each a whole frame.
type Queue = mpsc::UnboundedSender<Vec<u8>>;

/// The time limits of a client.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeouts {
    /// For the answer to `initialize`.
    pub start: Duration,
    /// For every other request, and for the server to take one message.
    pub request: Duration,
    /// How long the server must be silent for its diagnostics to count as settled.
    pub quiet: Duration,
    /// How long after a change what was published before it, or nothing at all, stands as the
    /// current answer: a server that publishes only what changed (rust-analyzer) says nothing
    /// for an edit that leaves a file as clean as it was, nor for a file that always was.
    pub stale: Duration,
}

struct Published {
    version: Option<i64>,
    items: Vec<Value>,
    at: Instant,
}

struct State {
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    published: HashMap<String, Published>,
    progress: HashSet<String>,
    last_activity: Option<Instant>,
    /// When a document was last opened, changed or closed. Any of them can change what is right
    /// for the others.
    last_change: Instant,
    /// Whether the server has been idle since it started: until then it may still be loading.
    loaded: bool,
    closed: Option<String>,
}

impl State {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            published: HashMap::new(),
            progress: HashSet::new(),
            last_activity: None,
            last_change: Instant::now(),
            loaded: false,
            closed: None,
        }
    }

    /// Whether the server has no work in progress and has been silent for a moment. One that has
    /// said nothing yet gets longer: its loading may not have begun.
    fn idle(&mut self, timeouts: &Timeouts) -> bool {
        let silent = match self.last_activity {
            Some(at) => at.elapsed() >= timeouts.quiet,
            None => self.last_change.elapsed() >= timeouts.stale,
        };
        let idle = self.progress.is_empty() && silent;
        self.loaded |= idle;
        idle
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Notify,
}

struct Document {
    path: String,
    version: i64,
    text: String,
    /// When it was last asked about.
    used: Instant,
}

/// What a document is filed under: its path, because a server may spell the same URI differently
/// from us (rust-analyzer leaves `+`, `@` and `(` unencoded, our encoder doesn't; others encode a
/// drive's colon).
fn key(uri: &str) -> String {
    uri::to_path(uri).map_or_else(|| uri.to_string(), |path| path.to_string_lossy().into_owned())
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A started server and its open documents.
pub(crate) struct Client {
    queue: Queue,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    /// Never reused, so a late publish for a document that was closed is older than any later one.
    next_version: AtomicI64,
    timeouts: Timeouts,
    documents: Mutex<HashMap<String, Document>>,
    /// Held from reading files until the server has them, so an older text can't replace a newer.
    pub(crate) syncing: tokio::sync::Mutex<()>,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Client {
    fn drop(&mut self) {
        self.tasks.iter().for_each(JoinHandle::abort);
    }
}

impl Client {
    /// Starts talking to a server: reads what it sends, and does the `initialize` handshake for
    /// the workspace at `root_uri`.
    pub(crate) async fn start(
        reader: Box<dyn AsyncRead + Send + Unpin>,
        writer: Box<dyn AsyncWrite + Send + Unpin>,
        root_uri: &str,
        timeouts: Timeouts,
    ) -> Result<Self, String> {
        let (queue, queued) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared { state: Mutex::new(State::new()), changed: Notify::new() });
        let tasks = [
            tokio::spawn(read_loop(reader, queue.clone(), Arc::clone(&shared))),
            tokio::spawn(write_loop(writer, queued, Arc::clone(&shared), timeouts.request)),
        ];
        let client = Self {
            queue,
            shared,
            next_id: AtomicU64::new(1),
            next_version: AtomicI64::new(1),
            timeouts,
            documents: Mutex::new(HashMap::new()),
            syncing: tokio::sync::Mutex::new(()),
            tasks,
        };
        let name = root_uri.rsplit('/').next().unwrap_or("workspace");
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "breacher"},
            "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": name}],
            "capabilities": {
                "textDocument": {
                    "synchronization": {"didSave": true},
                    "publishDiagnostics": {"versionSupport": true},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "hover": {"contentFormat": ["plaintext", "markdown"]},
                },
                "window": {"workDoneProgress": true},
                "workspace": {"configuration": true, "workspaceFolders": true},
            },
        });
        client.call("initialize", params, timeouts.start).await?;
        client.send(&[notification("initialized", json!({}))])?;
        Ok(client)
    }

    /// Whether the server is still there.
    pub(crate) fn is_alive(&self) -> bool {
        locked(&self.shared.state).closed.is_none()
    }

    /// Whether the server may not have loaded the project yet: it has not been idle since it
    /// started, so an empty answer proves nothing.
    pub(crate) fn is_loading(&self) -> bool {
        let mut state = locked(&self.shared.state);
        state.idle(&self.timeouts);
        !state.loaded
    }

    /// Whether the server reports work in progress.
    pub(crate) fn is_working(&self) -> bool {
        !locked(&self.shared.state).progress.is_empty()
    }

    /// Waits for the server to be idle; false when it wasn't by `deadline`.
    pub(crate) async fn idle(&self, deadline: Instant) -> bool {
        self.wait(deadline, |state| state.idle(&self.timeouts)).await
    }

    /// Makes the server's copy of the document `text`: opened the first time, replaced after a
    /// change, left alone when it is the same. Returns the version the server now has. Nothing is
    /// awaited: the messages are queued as the text is recorded, or neither happens.
    pub(crate) fn sync(&self, uri: &str, path: &str, language_id: &str, text: &str) -> Result<i64, String> {
        let mut documents = locked(&self.documents);
        if let Some(document) = documents.get_mut(uri) {
            document.used = Instant::now();
            return self.replace(uri, document, text);
        }
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        let document = json!({"uri": uri, "languageId": language_id, "version": version, "text": text});
        self.send_change(&[notification("textDocument/didOpen", json!({"textDocument": document})), saved(uri)])?;
        let document = Document { path: path.to_string(), version, text: text.to_string(), used: Instant::now() };
        documents.insert(uri.to_string(), document);
        Ok(version)
    }

    /// The open documents (URI and workspace-relative path), the last asked about first.
    pub(crate) fn documents(&self) -> Vec<(String, String)> {
        let documents = locked(&self.documents);
        let mut open: Vec<_> = documents.iter().map(|(uri, d)| (d.used, uri.clone(), d.path.clone())).collect();
        open.sort_by_key(|(used, ..)| std::cmp::Reverse(*used));
        open.into_iter().map(|(_, uri, path)| (uri, path)).collect()
    }

    /// Brings an open document up to `text`, or closes it when there is none: from then on the
    /// server goes by what is on disk.
    pub(crate) fn refresh(&self, uri: &str, text: Option<&str>) -> Result<(), String> {
        let mut documents = locked(&self.documents);
        let Some(document) = documents.get_mut(uri) else { return Ok(()) };
        if let Some(text) = text {
            return self.replace(uri, document, text).map(|_| ());
        }
        self.send_change(&[notification("textDocument/didClose", json!({"textDocument": {"uri": uri}}))])?;
        documents.remove(uri);
        locked(&self.shared.state).published.remove(&key(uri));
        Ok(())
    }

    fn replace(&self, uri: &str, document: &mut Document, text: &str) -> Result<i64, String> {
        if document.text == text {
            return Ok(document.version);
        }
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        let params = json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]});
        self.send_change(&[notification("textDocument/didChange", params), saved(uri)])?;
        document.version = version;
        document.text = text.to_string();
        Ok(version)
    }

    /// What the server reports for a document it has been given at `version`, once that has
    /// settled or `deadline` has passed; and whether it settled.
    pub(crate) async fn diagnostics(&self, uri: &str, version: i64, deadline: Instant) -> (Vec<Value>, bool) {
        let key = key(uri);
        let settled = self
            .wait(deadline, |state| {
                let since = state.last_change;
                let answered = state
                    .published
                    .get(&key)
                    .is_some_and(|p| p.at >= since && p.version.is_none_or(|published| published >= version));
                let waited = since.elapsed() >= if answered { self.timeouts.quiet } else { self.timeouts.stale };
                state.idle(&self.timeouts) && waited
            })
            .await;
        let items = locked(&self.shared.state).published.get(&key).map(|p| p.items.clone());
        (items.unwrap_or_default(), settled)
    }

    /// Waits until `done` says so; false when it didn't by `deadline`, or the server went first.
    async fn wait(&self, deadline: Instant, mut done: impl FnMut(&mut State) -> bool) -> bool {
        loop {
            let notified = self.shared.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = locked(&self.shared.state);
                if done(&mut state) {
                    return true;
                }
                if state.closed.is_some() {
                    return false;
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(left.min(self.timeouts.quiet / 2).max(Duration::from_millis(5))) => {}
            }
        }
    }

    /// One request with the usual time limit.
    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call(method, params, self.timeouts.request).await
    }

    async fn call(&self, method: &str, params: Value, limit: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = locked(&self.shared.state);
            if let Some(why) = &state.closed {
                return Err(why.clone());
            }
            state.pending.insert(id, tx);
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(why) = self.send(&[message]) {
            locked(&self.shared.state).pending.remove(&id);
            return Err(why);
        }
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err("the server stopped before it answered".into()),
            Err(_) => {
                locked(&self.shared.state).pending.remove(&id);
                let _ = self.send(&[notification("$/cancelRequest", json!({"id": id}))]);
                Err(format!("{method} got no answer in {} seconds", limit.as_secs()))
            }
        }
    }

    /// Queues messages, all of them or none.
    fn send(&self, messages: &[Value]) -> Result<(), String> {
        let frames = messages.iter().map(rpc::encode).collect::<Result<Vec<_>, _>>()?;
        if let Some(why) = &locked(&self.shared.state).closed {
            return Err(why.clone());
        }
        for frame in frames {
            self.queue.send(frame).map_err(|_| "the server stopped".to_string())?;
        }
        Ok(())
    }

    /// Queues messages about a document, after which what was published before is out of date.
    fn send_change(&self, messages: &[Value]) -> Result<(), String> {
        self.send(messages)?;
        locked(&self.shared.state).last_change = Instant::now();
        Ok(())
    }
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// Says a document is saved: what starts a server's slower checks.
fn saved(uri: &str) -> Value {
    notification("textDocument/didSave", json!({"textDocument": {"uri": uri}}))
}

fn close(shared: &Shared, why: String) {
    let mut state = locked(&shared.state);
    if state.closed.is_none() {
        for (_, waiting) in state.pending.drain() {
            let _ = waiting.send(Err(why.clone()));
        }
        state.closed = Some(why);
    }
    drop(state);
    shared.changed.notify_waiters();
}

async fn read_loop(reader: Box<dyn AsyncRead + Send + Unpin>, queue: Queue, shared: Arc<Shared>) {
    let mut reader = BufReader::new(reader);
    let why = loop {
        match rpc::read_message(&mut reader).await {
            Ok(Some(message)) => handle(&message, &queue, &shared),
            Ok(None) => break "the server closed its output".to_string(),
            Err(why) => break why,
        }
    };
    close(&shared, why);
}

/// Writes the queued messages one after another. A server that doesn't take one in time is taken to
/// be stuck, and the client ends.
async fn write_loop(
    mut writer: Box<dyn AsyncWrite + Send + Unpin>,
    mut queued: mpsc::UnboundedReceiver<Vec<u8>>,
    shared: Arc<Shared>,
    limit: Duration,
) {
    while let Some(frame) = queued.recv().await {
        let written = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        };
        let why = match tokio::time::timeout(limit, written).await {
            Ok(Ok(())) => continue,
            Ok(Err(err)) => format!("writing to the server failed: {err}"),
            Err(_) => format!("the server took no input for {} seconds", limit.as_secs()),
        };
        return close(&shared, why);
    }
}

fn handle(message: &Value, queue: &Queue, shared: &Shared) {
    let method = message.get("method").and_then(Value::as_str);
    match (message.get("id"), method) {
        (Some(id), Some(method)) => {
            let result = if method == "workspace/configuration" {
                let wanted = message.pointer("/params/items").and_then(Value::as_array).map_or(0, Vec::len);
                Value::Array(vec![Value::Null; wanted])
            } else {
                Value::Null
            };
            let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
            if let Ok(frame) = rpc::encode(&answer) {
                let _ = queue.send(frame);
            }
        }
        (Some(id), None) => {
            let Some(id) = id.as_u64() else { return };
            let answer = match message.get("error") {
                Some(error) => {
                    let text = error.get("message").and_then(Value::as_str).unwrap_or("an error");
                    Err(text.to_string())
                }
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            if let Some(waiting) = locked(&shared.state).pending.remove(&id) {
                let _ = waiting.send(answer);
            }
        }
        (None, Some("textDocument/publishDiagnostics")) => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let Some(uri) = params.get("uri").and_then(Value::as_str) else { return };
            let items = params.get("diagnostics").and_then(Value::as_array).cloned().unwrap_or_default();
            let version = params.get("version").and_then(Value::as_i64);
            let mut state = locked(&shared.state);
            let at = Instant::now();
            state.published.insert(key(uri), Published { version, items, at });
            state.last_activity = Some(at);
            drop(state);
            shared.changed.notify_waiters();
        }
        (None, Some("$/progress")) => {
            let token = match message.pointer("/params/token") {
                Some(Value::String(token)) => token.clone(),
                Some(other) => other.to_string(),
                None => return,
            };
            let mut state = locked(&shared.state);
            match message.pointer("/params/value/kind").and_then(Value::as_str) {
                Some("begin") => {
                    state.progress.insert(token);
                }
                Some("end") => {
                    state.progress.remove(&token);
                }
                _ => {}
            }
            state.last_activity = Some(Instant::now());
            drop(state);
            shared.changed.notify_waiters();
        }
        _ => {}
    }
}
