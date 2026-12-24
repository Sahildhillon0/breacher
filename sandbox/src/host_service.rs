//! A service in This directory (D-147): the program itself, in the root, with the same
//! pipes and process group as a language server here.
//!
//! Not isolated, like everything in [`HostSandbox`](crate::host::HostSandbox): the program
//! is the user's own, with the user's reach. It gets only an allowlist of this process's
//! environment (the same one the host MCP transport passes), never a stray secret of the
//! harness's; the spec's variables (a configured server's credentials) are added. Ending it
//! kills its process group, so what it started goes with it; a process that leaves the group
//! (`setsid`) outlives it, one more way this mode isn't isolated. On Windows the group is a
//! Job Object (D-182), which nothing it starts can leave. Its stderr's tail rides in
//! the `Closed` reason, the way the host MCP transport keeps it, so a server that can't start
//! says why.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use breacher_contracts::{OpenService, SandboxError, Service, ServiceEvent, ServiceSpec};

use crate::group::{self, Group};

/// How much of the program's stderr is kept, to say why it stopped.
const STDERR_KEPT: usize = 2_000;
/// How long `close` and `reset` wait for the service to end.
const PATIENCE: Duration = Duration::from_secs(10);
/// What a service is given of this process's environment (as the host MCP transport gives
/// it): nothing else, so a key the harness holds can't leak into a program that logs it.
const PASSED_ON: [&str; 12] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "APPDATA",
    "LOCALAPPDATA",
    "SHELL",
    "COMSPEC",
];

/// One running service, as the sandbox sees it (to end it on reset or drop).
#[derive(Debug)]
pub(crate) struct Running {
    pid: u32,
    group: Arc<Group>,
    why: Why,
    done: watch::Receiver<bool>,
}

/// The sandbox's services: several at once (a session may have several servers).
pub(crate) type Slot = Arc<Mutex<Vec<Running>>>;

/// Why a service was ended, once it was.
type Why = Arc<Mutex<Option<String>>>;

/// Ends every open service, if any, saying `why`, and waits for them to end.
pub(crate) async fn end(slot: &Slot, why: &str) {
    let running: Vec<Running> = slot.lock().map(|mut slot| std::mem::take(&mut *slot)).unwrap_or_default();
    for service in &running {
        set_why(&service.why, why);
        service.group.kill();
    }
    for mut service in running {
        let _ = tokio::time::timeout(PATIENCE, service.done.wait_for(|done| *done)).await;
    }
}

/// Ends the open services now, without waiting (the sandbox is being dropped).
pub(crate) fn end_now(slot: &Slot) {
    let running: Vec<Running> = slot.lock().map(|mut slot| std::mem::take(&mut *slot)).unwrap_or_default();
    for service in &running {
        set_why(&service.why, "the session ended");
        service.group.kill();
    }
}

fn set_why(why: &Why, reason: &str) {
    if let Ok(mut why) = why.lock() {
        why.get_or_insert_with(|| reason.to_string());
    }
}

/// Starts `spec.program` in `root`, without `hidden_env`, with the spec's own variables.
pub(crate) fn open(
    slot: &Slot,
    root: &Path,
    hidden_env: &[String],
    spec: ServiceSpec,
) -> Result<OpenService, SandboxError> {
    let unavailable = |what: &str| SandboxError::Unavailable(what.to_string());
    spec.validate().map_err(|why| unavailable(&format!("the service can't start: {why}")))?;
    // A batch file (as `npx.cmd` is) too: `std` runs one through `cmd` itself, with its path and
    // arguments quoted for it, where a `cmd /C` of ours broke on a path with a space.
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();
    for name in PASSED_ON {
        if hidden_env.iter().any(|hidden| hidden.eq_ignore_ascii_case(name)) {
            continue;
        }
        if let Ok(value) = std::env::var(name) {
            command.env(name, value);
        }
    }
    command.envs(spec.env.iter().map(|(name, value)| (name, value)));
    let (mut child, group) = group::spawn(&mut command)
        .map_err(|err| unavailable(&format!("the service `{}` can't start: {err}", spec.program)))?;
    let group = Arc::new(group);
    let pid = child.id().ok_or_else(|| unavailable("the service exited at once"))?;
    let (Some(stdin), Some(mut stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(unavailable("the service's pipes were not opened"));
    };

    // Bounded: a caller that stops reading makes the program wait, instead of memory growing.
    let (events, rx) = mpsc::channel::<ServiceEvent>(16);
    let (done_tx, done) = watch::channel(false);
    let why: Why = Arc::default();
    let said = Arc::new(Mutex::new(String::new()));
    {
        let said = Arc::clone(&said);
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if let Ok(mut tail) = said.lock() {
                            tail.push_str(&String::from_utf8_lossy(&buf[..n]));
                            let excess = tail.len().saturating_sub(STDERR_KEPT);
                            if excess > 0 {
                                let cut =
                                    (excess..=tail.len()).find(|&at| tail.is_char_boundary(at)).unwrap_or(tail.len());
                                tail.drain(..cut);
                            }
                        }
                    }
                }
            }
        });
    }
    let output_events = events.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if output_events.send(ServiceEvent::Output(buf[..n].to_vec())).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    {
        let why = Arc::clone(&why);
        tokio::spawn(async move {
            let status = child.wait().await.ok();
            let given = why.lock().ok().and_then(|mut why| why.take());
            let reason = given.unwrap_or_else(|| match status {
                Some(status) if status.success() => "the service exited".to_string(),
                Some(status) => match status.code() {
                    Some(code) => format!("the service exited with code {code}"),
                    None => "the service was killed".to_string(),
                },
                None => "the service ended".to_string(),
            });
            let reason = with_tail(reason, &said);
            let _ = events.send(ServiceEvent::Closed { reason }).await;
            let _ = done_tx.send(true);
        });
    }
    if let Ok(mut slot) = slot.lock() {
        slot.push(Running { pid, group: Arc::clone(&group), why: Arc::clone(&why), done: done.clone() });
    }
    let service =
        HostService { pid, group, why, done, writer: Arc::new(AsyncMutex::new(stdin)), slot: Arc::clone(slot) };
    let events = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) });
    Ok(OpenService { service: Box::new(service), events: Box::pin(events) })
}

/// `reason`, with the program's last stderr words when it said any.
fn with_tail(reason: String, said: &Mutex<String>) -> String {
    let said = said.lock().map(|tail| tail.trim().to_string()).unwrap_or_default();
    if said.is_empty() {
        return reason;
    }
    let tail: String = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let tail: String = tail.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{reason} ({tail})")
}

/// The handle of a host service.
struct HostService {
    pid: u32,
    group: Arc<Group>,
    why: Why,
    done: watch::Receiver<bool>,
    writer: Arc<AsyncMutex<tokio::process::ChildStdin>>,
    slot: Slot,
}

impl HostService {
    fn live(&self) -> Result<(), SandboxError> {
        if *self.done.borrow() || self.why.lock().is_ok_and(|why| why.is_some()) {
            return Err(SandboxError::Unavailable("the service has ended".into()));
        }
        Ok(())
    }

    /// Takes this service out of the sandbox's slot.
    fn leave_slot(&self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.retain(|running| running.pid != self.pid);
        }
    }
}

#[async_trait]
impl Service for HostService {
    async fn write(&self, bytes: &[u8]) -> Result<(), SandboxError> {
        self.live()?;
        let mut writer = self.writer.lock().await;
        writer
            .write_all(bytes)
            .await
            .map_err(|err| SandboxError::Unavailable(format!("the service didn't take the input: {err}")))?;
        writer
            .flush()
            .await
            .map_err(|err| SandboxError::Unavailable(format!("the service didn't take the input: {err}")))
    }

    async fn close(&self) -> Result<(), SandboxError> {
        self.leave_slot();
        if !*self.done.borrow() {
            set_why(&self.why, "it was closed");
            self.group.kill();
            let mut done = self.done.clone();
            let _ = tokio::time::timeout(PATIENCE, done.wait_for(|done| *done)).await;
        }
        Ok(())
    }
}

impl Drop for HostService {
    /// Synchronous, like the jobs' groups: when the app quits, no task runs again.
    fn drop(&mut self) {
        self.leave_slot();
        if !*self.done.borrow() {
            set_why(&self.why, "it was closed");
            self.group.kill();
        }
    }
}
