//! MCP over a child process's stdin and stdout: one JSON message per line.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio as Pipe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use super::{MESSAGE_CAP, McpError, Transport, Tree};

/// How much of what a server wrote to its stderr is kept, to say why it stopped.
const STDERR_KEPT: usize = 2_000;
/// Keeps a console program from opening a window of its own.
#[cfg(windows)]
pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type Writer = Arc<AsyncMutex<Box<dyn AsyncWrite + Send + Unpin>>>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>>;

/// What to run as a server.
#[derive(Debug, Clone)]
pub(crate) struct Spawn {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The whole environment the server gets: nothing else is passed on to it.
    pub env: Vec<(String, String)>,
}

impl Spawn {
    pub(crate) fn command(&self) -> Command {
        // On Windows std runs a batch file (as `npx.cmd` is) through `cmd` itself, and quotes its
        // arguments the way `cmd` reads them.
        let mut command = Command::new(&self.program);
        command.args(&self.args).current_dir(&self.cwd).env_clear().envs(self.env.iter().cloned());
        command.stdin(Pipe::piped()).stdout(Pipe::piped()).stderr(Pipe::piped()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        // The leader of a group of its own, so that [`Tree`] can end what it starts too.
        #[cfg(unix)]
        command.process_group(0);
        command
    }
}

/// A server behind a pair of byte streams: a child's, or any other for a test.
pub(crate) struct Stdio {
    writer: Writer,
    pending: Pending,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
    stderr: Arc<Mutex<String>>,
    timeout: Duration,
    tasks: Vec<JoinHandle<()>>,
    _tree: Option<Tree>,
}

impl Stdio {
    /// Starts the server `spec` describes.
    pub(crate) fn spawn(spec: &Spawn, timeout: Duration) -> Result<Self, McpError> {
        let program = spec.program.display().to_string();
        let failed = |err: std::io::Error| McpError::Spawn { program: program.clone(), why: err.to_string() };
        let mut tree = Tree::spawn(spec).map_err(failed)?;
        let child = tree.child().map_err(failed)?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(McpError::Spawn { program, why: "its streams could not be piped".into() });
        };
        let said = Arc::new(Mutex::new(String::new()));
        let mut stdio = Self::over_with_reason(stdout, stdin, timeout, Arc::clone(&said));
        stdio.tasks.push(tokio::spawn(keep_tail(stderr, said)));
        stdio._tree = Some(tree);
        Ok(stdio)
    }

    /// A server that reads requests from `writer`'s other end and answers on `reader`'s.
    #[cfg(test)]
    pub(crate) fn over(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
        timeout: Duration,
    ) -> Self {
        Self::over_with_reason(reader, writer, timeout, Arc::new(Mutex::new(String::new())))
    }

    /// As [`Stdio::over`], but what `said` holds is what closed the connection is said with:
    /// a spawned server's stderr tail, or a sandboxed one's closed reason (D-147).
    pub(crate) fn over_with_reason(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
        timeout: Duration,
        said: Arc<Mutex<String>>,
    ) -> Self {
        let writer: Writer = Arc::new(AsyncMutex::new(Box::new(writer)));
        let pending = Pending::default();
        let closed = Arc::new(AtomicBool::new(false));
        let read = tokio::spawn(read_loop(
            reader,
            Arc::clone(&writer),
            Arc::clone(&pending),
            Arc::clone(&closed),
            Arc::clone(&said),
        ));
        Self { writer, pending, next: AtomicU64::new(1), closed, stderr: said, timeout, tasks: vec![read], _tree: None }
    }

    fn closed_error(&self) -> McpError {
        closed_error(&self.stderr)
    }

    async fn send(&self, message: &Value) -> Result<(), McpError> {
        let mut line = message.to_string();
        line.push('\n');
        let mut writer = self.writer.lock().await;
        let written = async {
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await
        };
        written.await.map_err(|_| self.closed_error())
    }
}

impl Drop for Stdio {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[async_trait]
impl Transport for Stdio {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(self.closed_error());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (answer, answered) = oneshot::channel();
        self.pending.lock().unwrap_or_else(PoisonError::into_inner).insert(id, answer);
        if self.closed.load(Ordering::SeqCst) {
            self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            return Err(self.closed_error());
        }
        let sent = self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
        if let Err(err) = sent {
            self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            return Err(err);
        }
        match tokio::time::timeout(self.timeout, answered).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(self.closed_error()),
            Err(_) => {
                self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                Err(McpError::Timeout(self.timeout))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(self.closed_error());
        }
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params })).await
    }
}

fn closed_error(stderr: &Mutex<String>) -> McpError {
    let said = stderr.lock().unwrap_or_else(PoisonError::into_inner).trim().to_string();
    McpError::Closed(if said.is_empty() { String::new() } else { format!(", saying: {said}") })
}

/// Keeps the end of what the server writes to its stderr in `said`, until it closes. Read as bytes,
/// whole or not UTF-8 as they may be: a server whose stderr is no longer read may stop.
async fn keep_tail(mut stderr: impl AsyncRead + Unpin, said: Arc<Mutex<String>>) {
    let mut tail = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        tail.extend_from_slice(&chunk[..read]);
        tail.drain(..tail.len().saturating_sub(STDERR_KEPT));
        *said.lock().unwrap_or_else(PoisonError::into_inner) = String::from_utf8_lossy(&tail).replace("\r\n", "\n");
    }
}

/// Reads the server's messages until it closes: answers go to the request waiting for them, a
/// request of the server's own gets the only answer a client this small can give, and anything
/// that isn't a message (a banner on stdout) is skipped. A message past the cap ends the connection.
async fn read_loop(
    reader: impl AsyncRead + Send + Unpin,
    writer: Writer,
    pending: Pending,
    closed: Arc<AtomicBool>,
    stderr: Arc<Mutex<String>>,
) {
    let mut reader = BufReader::new(reader);
    let mut too_large = false;
    loop {
        // Read as bytes: a banner in the console's code page is not UTF-8, and must not end the loop.
        let mut line = Vec::new();
        let read = (&mut reader).take(MESSAGE_CAP as u64 + 1).read_until(b'\n', &mut line).await;
        if !matches!(read, Ok(1..)) {
            break;
        }
        if line.len() > MESSAGE_CAP {
            too_large = true;
            break;
        }
        let Ok(message) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line)) else { continue };
        match (message.get("id"), message.get("method").and_then(Value::as_str)) {
            (Some(id), None) => {
                let Some(id) = id.as_u64() else { continue };
                let waiting = pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                if let Some(waiting) = waiting {
                    let _ = waiting.send(super::answer_of(&message));
                }
            }
            (Some(id), Some(method)) => {
                let reply = if method == "ping" {
                    json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } })
                };
                let mut line = reply.to_string();
                line.push('\n');
                let mut writer = writer.lock().await;
                let _ = writer.write_all(line.as_bytes()).await;
                let _ = writer.flush().await;
            }
            _ => {}
        }
    }
    closed.store(true, Ordering::SeqCst);
    let waiting: Vec<_> = pending.lock().unwrap_or_else(PoisonError::into_inner).drain().collect();
    for (_, waiting) in waiting {
        let _ = waiting.send(Err(if too_large { super::too_large() } else { closed_error(&stderr) }));
    }
}
