//! A child process together with what it starts. `npx` and every `.cmd` shim are only launchers,
//! so ending the child alone would leave the real server or indexer running.
//!
//! Only a drop ends the tree. On Unix the child leads a group of its own, so a signal the terminal
//! sends Breacher (it was closed, or ctrl-c outside raw mode) does not reach it: when that kills Breacher
//! before anything is dropped, an indexer, or a server that ignores its closed stdin, runs on.

use std::io;
use std::process::Output;

use tokio::io::AsyncReadExt;
use tokio::process::Child;

use super::Spawn;

/// A running child. Dropping it ends the child and what it started, unless it has been waited for.
pub(crate) struct Tree {
    child: Option<Child>,
}

impl Tree {
    pub(crate) fn spawn(spec: &Spawn) -> io::Result<Self> {
        Ok(Self { child: Some(spec.command().spawn()?) })
    }

    pub(crate) fn child(&mut self) -> io::Result<&mut Child> {
        self.child.as_mut().ok_or_else(|| io::Error::other("the process has ended"))
    }

    /// Runs it to its end with an empty stdin. Dropping the future ends the whole tree.
    pub(crate) async fn output(mut self) -> io::Result<Output> {
        let child = self.child()?;
        drop(child.stdin.take());
        let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(io::Error::other("its streams could not be piped"));
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr))?;
        // Last, because once it is waited for its id may be another process's.
        let status = child.wait().await?;
        Ok(Output { status, stdout, stderr })
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            end(child);
        }
    }
}

/// Kills the process group the child leads. The child itself has not been reaped (it would have
/// no id), so the group's id cannot have been given to another one.
#[cfg(unix)]
fn end(child: Child) {
    use rustix::process::{Pid, Signal, kill_process_group};
    if let Some(group) = child.id().and_then(|pid| Pid::from_raw(pid as i32)) {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// Has `taskkill` end the tree. It finds the tree through the child, so the child must outlive
/// it; a thread waits for that, since a drop must not block. If Breacher quits meanwhile, `taskkill`
/// still finishes.
#[cfg(windows)]
fn end(mut child: Child) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let Some(pid) = child.id() else { return };
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let windows = std::env::var("SYSTEMROOT").unwrap_or_else(|_| r"C:\Windows".into());
    let killer = Command::new(format!(r"{windows}\System32\taskkill.exe"))
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(super::stdio::CREATE_NO_WINDOW)
        .spawn();
    // Without it, dropping the child still ends the child itself.
    let Ok(mut killer) = killer else { return };
    let _ = std::thread::Builder::new().name("end-tree".into()).spawn(move || {
        let _ = killer.wait();
        drop(child);
    });
}

#[cfg(not(any(unix, windows)))]
fn end(_child: Child) {}
