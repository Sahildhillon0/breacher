//! The background service end to end (Stage 13, #9, D-151): a real `breacher --serve` on a scratch
//! data directory and socket, a client that attaches, reads frames, sends a key, detaches and
//! re-attaches, and the engine still running with no client at all.
//!
//! The wire types are the harness's own source, compiled into this test: the binary has no
//! library to import them from, and the test speaks exactly what the service speaks.
#![cfg(any(unix, windows))]

#[path = "../src/wire.rs"]
#[allow(dead_code)]
mod wire;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use wire::{ClientMessage, ServerMessage, WireFrame, WireInput, WireKeyCode};

/// How long one message may take: generous, since the service starts a whole engine.
const WAIT: Duration = Duration::from_secs(20);

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A service process on its own data directory, killed and cleaned up when the test ends.
struct Service {
    child: Child,
    data: PathBuf,
}

impl Service {
    fn start() -> Self {
        // A short base on macOS: its temporary directory is long, the data directory adds
        // `Library/Application Support`, and a socket's path can't pass 104 bytes there.
        let base = if cfg!(target_os = "macos") { PathBuf::from("/tmp") } else { std::env::temp_dir() };
        let data =
            base.join(format!("breacher-serve-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&data).unwrap();
        let child = Self::spawn(&data);
        let service = Self { child, data };
        service.wait_ready();
        service
    }

    fn spawn(data: &Path) -> Child {
        breacher(data, &["--serve", "--fake"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("breacher runs")
    }

    /// Where the service keeps its socket or pipe file, with HOME, XDG_DATA_HOME and
    /// LOCALAPPDATA set to `data`.
    fn dir(&self) -> PathBuf {
        let dir = if cfg!(target_os = "macos") {
            self.data.join("Library").join("Application Support")
        } else {
            self.data.clone()
        };
        dir.join("breacher")
    }

    fn wait_ready(&self) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if runtime.block_on(connect(&self.dir())).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the service didn't listen in {}", self.dir().display());
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Waits for the service to end by itself, as it does on Shutdown.
    fn wait_exit(&mut self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "the service ended with {status}");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the service didn't stop");
    }
}

/// The real binary on the data directory `data`, with no key of the user's.
fn breacher(data: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_breacher"));
    command.args(args).env("XDG_DATA_HOME", data).env("HOME", data).env("LOCALAPPDATA", data).stdin(Stdio::null());
    for key in ["ANTHROPIC", "GEMINI", "OPENAI", "MISTRAL", "GROQ", "CONTEXT7"] {
        command.env_remove(format!("{key}_API_KEY"));
    }
    command
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

/// A connection to the service, whichever transport this OS has.
trait Duplex: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Duplex for T {}

/// What `serve.pipe` holds on Windows (D-184).
#[cfg(windows)]
#[derive(serde::Deserialize)]
struct PipeFile {
    pipe: String,
    token: String,
}

/// The service's address on Windows: the pipe and the token its Hello must carry.
#[cfg(windows)]
fn pipe_file(dir: &Path) -> Option<PipeFile> {
    serde_json::from_str(&std::fs::read_to_string(dir.join("serve.pipe")).ok()?).ok()
}

/// Connects to the service whose files are in `dir`.
async fn connect(dir: &Path) -> std::io::Result<Box<dyn Duplex>> {
    #[cfg(unix)]
    {
        Ok(Box::new(tokio::net::UnixStream::connect(dir.join("serve.sock")).await?))
    }
    #[cfg(windows)]
    {
        let file = pipe_file(dir).ok_or_else(|| std::io::Error::other("no serve.pipe yet"))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&file.pipe) {
                // ERROR_PIPE_BUSY: every instance is taken for a moment.
                Err(err) if err.raw_os_error() == Some(231) && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => return Ok(Box::new(other?)),
            }
        }
    }
}

/// An attached client: writes the wire to the service, reads its messages on a task.
struct Client {
    runtime: Option<tokio::runtime::Runtime>,
    outgoing: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    incoming: Receiver<ServerMessage>,
}

impl Client {
    fn attach(dir: &Path) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let stream = runtime.block_on(connect(dir)).expect("the service listens");
        let (read, mut write) = tokio::io::split(stream);
        let (tx, incoming) = mpsc::channel();
        runtime.spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<ServerMessage>(&line) else { continue };
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        let (outgoing, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        runtime.spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(bytes) = rx.recv().await {
                if write.write_all(&bytes).await.is_err() || write.flush().await.is_err() {
                    break;
                }
            }
        });
        let mut client = Self { runtime: Some(runtime), outgoing, incoming };
        client.send(&ClientMessage::Hello { protocol: wire::PROTOCOL });
        client.send(&ClientMessage::Input(WireInput::Resize { columns: 100, rows: 30 }));
        client
    }

    /// Attaches once the previous client's connection has been let go of.
    fn attach_when_free(dir: &Path) -> Self {
        let deadline = Instant::now() + WAIT;
        loop {
            let mut client = Self::attach(dir);
            match client.next(WAIT) {
                Some(ServerMessage::Hello { protocol, directory, token }) => {
                    assert_eq!(protocol, wire::PROTOCOL);
                    assert!(!directory.is_empty(), "the service says where it works");
                    #[cfg(windows)]
                    assert_eq!(Some(token), pipe_file(dir).map(|file| file.token), "the Hello proves the service");
                    #[cfg(unix)]
                    assert!(token.is_empty(), "no token on Unix");
                    return client;
                }
                Some(ServerMessage::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => panic!("couldn't attach: {other:?}"),
            }
        }
    }

    fn send(&mut self, message: &ClientMessage) {
        let mut bytes = serde_json::to_vec(message).unwrap();
        bytes.push(b'\n');
        self.outgoing.send(bytes).unwrap();
    }

    fn next(&mut self, within: Duration) -> Option<ServerMessage> {
        self.incoming.recv_timeout(within).ok()
    }

    /// The next frame, skipping anything else.
    fn frame(&mut self, within: Duration) -> WireFrame {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next(left) {
                Some(ServerMessage::Frame(frame)) => return frame,
                Some(_) => {}
                None => panic!("no frame arrived in time"),
            }
        }
    }

    /// Reads frames until one's screen matches, and returns it.
    fn wait_frame(&mut self, within: Duration, matches: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + within;
        loop {
            let frame = self.frame(deadline.saturating_duration_since(Instant::now()));
            let screen = screen(&frame);
            if matches(&screen) {
                return screen;
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Let what was sent go out, then drop both halves: the connection closes and the
        // service sees the client go.
        std::thread::sleep(Duration::from_millis(50));
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(200));
        }
    }
}

fn screen(frame: &WireFrame) -> String {
    frame
        .rows
        .iter()
        .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn key(code: WireKeyCode) -> ClientMessage {
    ClientMessage::Input(WireInput::Key { code, modifiers: vec![] })
}

/// The engine outlives its client: after a detach it is still running, and a new client
/// re-attaches to the same screen and conversation.
#[test]
fn the_engine_keeps_running_after_the_client_leaves_and_reattaches() {
    let mut service = Service::start();
    let mut client = Client::attach_when_free(&service.dir());
    // The first frame may still say that the sandboxes are being looked for.
    client.wait_frame(WAIT, |screen| screen.contains("Where should the agent work?"));

    // Answer the place question: the fake session starts.
    client.send(&key(WireKeyCode::Enter));
    client.wait_frame(WAIT, |screen| screen.contains("demo's in-memory sandbox"));

    // Type into the message input.
    for ch in ['h', 'i'] {
        client.send(&key(WireKeyCode::Char(ch)));
    }
    client.wait_frame(WAIT, |screen| screen.contains("> hi"));

    // Only one client at a time: a second attach is refused.
    let mut second = Client::attach(&service.dir());
    assert_eq!(second.next(WAIT), Some(ServerMessage::Busy));

    // Detach; the engine goes on.
    drop(client);
    std::thread::sleep(Duration::from_millis(300));
    assert!(service.running(), "the engine keeps running with no client attached");

    // Re-attach: the same screen, with what was typed, still there.
    let mut again = Client::attach_when_free(&service.dir());
    let restored = screen(&again.frame(WAIT));
    assert!(restored.contains("> hi"), "{restored}");
    assert!(restored.contains("demo's in-memory sandbox"), "{restored}");

    // Stopping the service ends it, and the process.
    again.send(&ClientMessage::Shutdown);
    drop(again);
    service.wait_exit();
}

/// The service runs with nobody attached at all, and a client that comes later gets the
/// current screen.
#[test]
fn the_engine_runs_with_no_client_attached() {
    let mut service = Service::start();
    let client = Client::attach_when_free(&service.dir());
    drop(client);
    std::thread::sleep(Duration::from_millis(500));
    assert!(service.running(), "the service outlives its only client");

    let mut again = Client::attach_when_free(&service.dir());
    let frame = screen(&again.frame(WAIT));
    assert!(frame.contains("Where should the agent work?"), "{frame}");
    again.send(&ClientMessage::Shutdown);
    drop(again);
    service.wait_exit();
}

/// `breacher --stop` returns once the service is gone, so the `breacher` started next (as the update tells
/// the user to) neither joins one on its way out nor finds its lock taken. The attached client is
/// told, instead of losing its connection without a word.
#[test]
fn stopping_waits_until_a_new_service_can_start() {
    let mut service = Service::start();
    let mut client = Client::attach_when_free(&service.dir());
    client.wait_frame(WAIT, |screen| screen.contains("Where should the agent work?"));
    client.send(&key(WireKeyCode::Enter));
    client.wait_frame(WAIT, |screen| screen.contains("demo's in-memory sandbox"));

    let stop = breacher(&service.data, &["--stop"]).output().expect("breacher runs");
    let said = String::from_utf8_lossy(&stop.stdout);
    assert!(stop.status.success() && said.contains("has stopped"), "{stop:?}");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    assert!(runtime.block_on(connect(&service.dir())).is_err(), "nothing listens any more");
    // The lock is free too: a new one starts in its place.
    let mut old = std::mem::replace(&mut service.child, Service::spawn(&service.data));
    service.wait_ready();
    assert!(service.running());
    let ended = old.wait().unwrap();
    assert!(ended.success(), "{ended}");

    let deadline = Instant::now() + WAIT;
    loop {
        match client.next(deadline.saturating_duration_since(Instant::now())) {
            Some(ServerMessage::Stopping) => break,
            Some(_) => {}
            None => panic!("the client wasn't told"),
        }
    }
}

/// A SIGTERM ends the service in good order; a hangup, its terminal closing, doesn't (D-151).
#[cfg(unix)]
#[test]
fn a_signal_ends_the_service_in_good_order() {
    let mut service = Service::start();
    let pid = service.child.id().to_string();
    let signal = |name: &str| assert!(Command::new("kill").args([name, &pid]).status().unwrap().success());
    signal("-HUP");
    std::thread::sleep(Duration::from_millis(300));
    assert!(service.running(), "a hangup is not for it");
    signal("-TERM");
    service.wait_exit();
}

/// The socket is the same user's only: a 0700 directory and a 0600 socket.
#[cfg(unix)]
#[test]
fn the_socket_is_private_to_this_user() {
    use std::os::unix::fs::PermissionsExt;
    let service = Service::start();
    let dir = service.dir();
    let socket = dir.join("serve.sock");
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "the directory");
    assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600, "the socket");
}

/// On Windows (D-184) the pipe's name is random and the token long, both only in the user's
/// file; a second service on the same data directory refuses to start; and stopping the
/// service removes the file, so no client finds a pipe that isn't the service's.
#[cfg(windows)]
#[test]
fn the_pipe_is_named_at_random_and_stopping_removes_its_file() {
    let mut service = Service::start();
    let file = pipe_file(&service.dir()).expect("serve.pipe");
    let name = file.pipe.strip_prefix(r"\\.\pipe\breacher-serve-").expect("a Breacher pipe");
    assert!(name.len() >= 32 && name.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
    assert!(file.token.len() >= 64 && file.token.chars().all(|c| c.is_ascii_hexdigit()));

    let second = Command::new(env!("CARGO_BIN_EXE_breacher"))
        .args(["--serve", "--fake"])
        .env("LOCALAPPDATA", &service.data)
        .stdin(Stdio::null())
        .output()
        .expect("the breacher binary runs");
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"), "{second:?}");
    assert!(service.running(), "the first service is untouched");

    let mut client = Client::attach_when_free(&service.dir());
    client.send(&ClientMessage::Shutdown);
    drop(client);
    service.wait_exit();
    assert!(!service.dir().join("serve.pipe").exists(), "the pipe's file outlived the service");
}
