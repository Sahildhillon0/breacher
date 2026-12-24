//! The `ctrl+t` terminal on Windows (D-183): a shell on a pseudo console, in a Job Object of
//! its own. This directory runs the user's shell on the host; the Windows sandbox runs
//! `cmd.exe` in its AppContainer. Both behave as the Unix terminals do (D-066): one at a time,
//! output read on a thread of its own at most a few chunks ahead of the events' reader (past
//! that the console's pipe fills and the shell waits, so nothing is dropped), and ending it
//! kills everything it started.

use std::fs::File;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

use breacher_contracts::{OpenTerminal, SandboxError, Terminal, TerminalEvent, TerminalSize};

use super::pty::{Session, Size};
use super::tree::Tree;

/// Chunks of output read ahead of the events' reader.
const AHEAD: usize = 4;
/// How long the output may take to finish once the shell has exited.
const DRAIN: Duration = Duration::from_secs(2);
/// How long `close` and `reset` wait for the terminal to end.
const PATIENCE: Duration = Duration::from_secs(10);

/// Why the terminal was ended, once it was.
type Why = Arc<Mutex<Option<String>>>;

/// The open terminal, as the sandbox sees it (to end it on reset or drop).
#[derive(Debug)]
pub(crate) struct Running {
    pid: u32,
    why: Why,
    done: watch::Receiver<bool>,
    tree: Arc<Tree>,
}

/// The sandbox's terminal slot: one at a time.
pub(crate) type Slot = Arc<Mutex<Option<Running>>>;

/// Ends the open terminal, if any, saying `why`, and waits for it to end.
pub(crate) async fn end(slot: &Slot, why: &str) {
    let running = slot.lock().ok().and_then(|mut slot| slot.take());
    if let Some(mut running) = running {
        hang_up(&running.tree, &running.why, why);
        let _ = tokio::time::timeout(PATIENCE, running.done.wait_for(|done| *done)).await;
    }
}

/// Ends the open terminal now, without waiting (the sandbox is being dropped).
pub(crate) fn end_now(slot: &Slot) {
    if let Some(running) = slot.lock().ok().and_then(|mut slot| slot.take()) {
        hang_up(&running.tree, &running.why, "the session ended");
    }
}

/// Records `reason` (the first one given wins) and kills everything in the terminal's job.
fn hang_up(tree: &Tree, why: &Why, reason: &str) {
    if let Ok(mut why) = why.lock() {
        why.get_or_insert_with(|| reason.to_string());
    }
    tree.kill();
}

/// The console size for a terminal size.
pub(crate) fn size(size: TerminalSize) -> Size {
    Size { cols: size.cols, rows: size.rows }
}

/// Opens a terminal: `start` makes the shell on a pseudo console of the given size.
pub(crate) fn open(
    slot: &Slot,
    terminal_size: TerminalSize,
    start: impl FnOnce(Size) -> std::io::Result<(Session, Tree)>,
) -> Result<OpenTerminal, SandboxError> {
    let mut taken = slot.lock().map_err(|_| SandboxError::Unavailable("the terminal broke".into()))?;
    if taken.as_ref().is_some_and(|running| !*running.done.borrow()) {
        return Err(SandboxError::Unavailable("a terminal is already open".into()));
    }
    let (mut session, tree) = start(size(terminal_size))
        .map_err(|err| SandboxError::Unavailable(format!("couldn't open a terminal: {err}")))?;
    let (Some(input), Some(output)) = (session.input.take(), session.output.take()) else {
        return Err(SandboxError::Unavailable("the terminal's pipes were not opened".into()));
    };
    let pid = session.pid();
    let session = Arc::new(session);
    let tree = Arc::new(tree);

    let (events, rx) = mpsc::channel(AHEAD);
    let (done_tx, done) = watch::channel(false);
    let why = Why::default();
    let (chunks, chunks_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(AHEAD);
    std::thread::spawn(move || read_console(output, chunks));
    {
        let (session, tree, reason) = (Arc::clone(&session), Arc::clone(&tree), Arc::clone(&why));
        std::thread::spawn(move || {
            // The only sender of events, so nothing can follow `Closed`.
            let mut exited_at: Option<Instant> = None;
            let mut status = None;
            loop {
                match chunks_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(chunk) => {
                        // Nobody reads the events: keep the shell from blocking on its output.
                        let _ = events.blocking_send(TerminalEvent::Output(chunk));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                if exited_at.is_none() {
                    if let Ok(Some(code)) = session.wait(0) {
                        status = Some(code);
                        exited_at = Some(Instant::now());
                        // What it left in its job goes with it; closing the console ends the
                        // output once it is read, so the reader above stops. Closing may wait
                        // for that reading, so not on this thread.
                        tree.kill();
                        let session = Arc::clone(&session);
                        std::thread::spawn(move || session.close());
                    }
                }
                if exited_at.is_some_and(|at| at.elapsed() > DRAIN) {
                    break;
                }
            }
            let given = reason.lock().ok().and_then(|mut why| why.take());
            let reason = given.unwrap_or_else(|| match status {
                Some(0) => "the shell exited".to_string(),
                Some(code) => format!("the shell exited with code {code}"),
                None => "the shell ended".to_string(),
            });
            let _ = events.blocking_send(TerminalEvent::Closed { reason });
            let _ = done_tx.send(true);
        });
    }
    *taken = Some(Running { pid, why: Arc::clone(&why), done: done.clone(), tree: Arc::clone(&tree) });
    let terminal =
        WinTerminal { pid, why, done, tree, session, writer: Arc::new(Mutex::new(input)), slot: Arc::clone(slot) };
    let events = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) });
    Ok(OpenTerminal { terminal: Box::new(terminal), events: Box::pin(events) })
}

/// Opens This directory's terminal: the user's shell in `root`, on the host, in a Job Object
/// of its own, with this process's environment less `hidden_env`.
pub(crate) fn open_host(
    slot: &Slot,
    root: &std::path::Path,
    shell: Option<&std::path::PathBuf>,
    hidden_env: &[String],
    size: TerminalSize,
) -> Result<OpenTerminal, SandboxError> {
    let line = host_shell(shell);
    let vars: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| !hidden_env.iter().any(|hidden| hidden.eq_ignore_ascii_case(name)))
        // Names Windows keeps for drives' current folders (`=C:`) can't be passed on.
        .filter(|(name, _)| !name.is_empty() && !name.contains('='))
        .collect();
    let env = crate::winplan::env_block(&vars).map_err(SandboxError::Unavailable)?;
    open(slot, size, |size| {
        let tree = Tree::new()?;
        let session = super::pty::spawn(&line, root, &env, size, tree.job(), None)?;
        Ok((session, tree))
    })
}

/// The command line of This directory's shell: `shell` when it is a Windows path to a program
/// that exists (a Unix-style `$SHELL` such as Git Bash's `/usr/bin/bash` is not), else Windows
/// PowerShell, else `%ComSpec%`.
pub(crate) fn host_shell(shell: Option<&std::path::PathBuf>) -> String {
    let quote = |path: &std::path::Path| {
        crate::winplan::quote_arg(&path.to_string_lossy()).unwrap_or_else(|_| path.display().to_string())
    };
    if let Some(shell) = shell.filter(|shell| shell.is_absolute() && shell.is_file()) {
        return quote(shell);
    }
    let system = std::env::var_os("SystemRoot").map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from);
    let powershell = system.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
    if powershell.is_file() {
        return format!("{} -NoLogo", quote(&powershell));
    }
    let cmd = std::env::var_os("ComSpec").map_or_else(|| system.join("System32").join("cmd.exe"), Into::into);
    quote(&cmd)
}

/// Reads the console's output until it ends, handing each chunk on (and waiting while
/// `AHEAD` are queued).
fn read_console(mut output: File, chunks: std::sync::mpsc::SyncSender<Vec<u8>>) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match output.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if chunks.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        }
    }
}

/// The handle of a Windows terminal.
struct WinTerminal {
    pid: u32,
    why: Why,
    done: watch::Receiver<bool>,
    tree: Arc<Tree>,
    session: Arc<Session>,
    writer: Arc<Mutex<File>>,
    slot: Slot,
}

impl WinTerminal {
    fn live(&self) -> Result<(), SandboxError> {
        if *self.done.borrow() || self.why.lock().is_ok_and(|why| why.is_some()) {
            Err(SandboxError::Unavailable("the terminal has ended".into()))
        } else {
            Ok(())
        }
    }

    /// Clears the sandbox's slot if it still holds this terminal.
    fn leave_slot(&self) {
        if let Ok(mut slot) = self.slot.lock() {
            if slot.as_ref().is_some_and(|running| running.pid == self.pid) {
                *slot = None;
            }
        }
    }
}

#[async_trait]
impl Terminal for WinTerminal {
    async fn write(&self, input: &[u8]) -> Result<(), SandboxError> {
        self.live()?;
        let (writer, input) = (Arc::clone(&self.writer), input.to_vec());
        // Blocks while the console isn't reading, so off the runtime's threads.
        let written = tokio::task::spawn_blocking(move || {
            let mut writer = writer.lock().map_err(|_| std::io::Error::other("the terminal broke"))?;
            writer.write_all(&input).and_then(|()| writer.flush())
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(SandboxError::Unavailable(format!("the terminal didn't take the input: {err}"))),
            Err(err) => Err(SandboxError::Unavailable(format!("the terminal didn't take the input: {err}"))),
        }
    }

    async fn resize(&self, size: TerminalSize) -> Result<(), SandboxError> {
        self.live()?;
        self.session.resize(self::size(size)).map_err(|err| SandboxError::Unavailable(format!("resize: {err}")))
    }

    async fn close(&self) -> Result<(), SandboxError> {
        self.leave_slot();
        if !*self.done.borrow() {
            hang_up(&self.tree, &self.why, "it was closed");
            let mut done = self.done.clone();
            let _ = tokio::time::timeout(PATIENCE, done.wait_for(|done| *done)).await;
        }
        Ok(())
    }
}

impl Drop for WinTerminal {
    /// Synchronous: when the app quits, no task runs again.
    fn drop(&mut self) {
        self.leave_slot();
        if !*self.done.borrow() {
            hang_up(&self.tree, &self.why, "it was closed");
        }
    }
}
