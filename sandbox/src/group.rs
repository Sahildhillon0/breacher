//! A command started on the host together with everything it starts, so all of it can be ended
//! at once: its process group on Unix, a Job Object on Windows (D-182). Used by This directory's
//! commands, jobs, services and language servers.

use std::io;

use tokio::process::{Child, Command};

/// What a spawned command and its descendants are, as one thing to kill.
#[derive(Debug)]
pub(crate) struct Group {
    #[cfg(unix)]
    pid: Option<u32>,
    #[cfg(windows)]
    tree: crate::windows::tree::Tree,
}

impl Group {
    /// Kills the command and everything it started (on Unix, what is still in its group).
    pub(crate) fn kill(&self) {
        #[cfg(unix)]
        if let Some(group) = self.pid.and_then(|pid| rustix::process::Pid::from_raw(pid as i32)) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        self.tree.kill();
    }
}

/// A foreground command's group: killed when this is dropped (an interrupt drops the command's
/// future), unless it has been already. Never twice: once the command is reaped and its group is
/// empty, Unix may give the group's id to another.
pub(crate) struct Leash(Option<Group>);

impl Leash {
    pub(crate) fn new(group: Group) -> Self {
        Self(Some(group))
    }

    /// Kills the group now.
    pub(crate) fn kill(&mut self) {
        if let Some(group) = self.0.take() {
            group.kill();
        }
    }
}

impl Drop for Leash {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Spawns `command` as the leader of a new group (Unix) or in a Job Object of its own
/// (Windows, where it is started suspended and resumed only once inside).
pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Group)> {
    #[cfg(unix)]
    {
        command.process_group(0);
        let child = command.spawn()?;
        let pid = child.id();
        Ok((child, Group { pid }))
    }
    #[cfg(windows)]
    {
        let (child, tree) = crate::windows::tree::spawn(command)?;
        Ok((child, Group { tree }))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok((command.spawn()?, Group {}))
    }
}
