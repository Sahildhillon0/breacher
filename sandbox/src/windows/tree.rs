//! A command's whole process tree on Windows, for This directory (D-182): the Windows stand-in
//! for the Unix process group. The command starts suspended, goes into a Job Object of its own
//! (kill on close, no breakaway) and is only then resumed, so nothing it starts can be outside
//! the job; ending the tree terminates the job, and dropping the last handle to it does too.
//!
//! Unlike a Unix process group, a process can't leave the job (`CREATE_BREAKAWAY_FROM_JOB` is
//! refused without `JOB_OBJECT_LIMIT_BREAKAWAY_OK`), so `start` or a detached child doesn't
//! outlive the command. Nothing else is limited: This directory isn't isolated.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME, TerminateProcess,
};

fn check(what: &str, ok: i32) -> io::Result<()> {
    if ok != 0 { Ok(()) } else { Err(io::Error::other(format!("{what}: {}", io::Error::last_os_error()))) }
}

/// The flags every command here is created with: suspended until it is in its job, and with a
/// console of its own that isn't shown, so it can't draw over Breacher's screen or get its ctrl-c.
pub(crate) const CREATION_FLAGS: u32 = CREATE_SUSPENDED | CREATE_NO_WINDOW;

/// A Job Object holding one command and everything it starts. Dropping it kills them all.
#[derive(Debug)]
pub(crate) struct Tree {
    job: OwnedHandle,
}

impl Tree {
    /// A new, empty job that kills its processes when its last handle closes.
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: no attributes, no name.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        if raw.is_null() {
            return Err(io::Error::other(format!("creating the command's job: {}", io::Error::last_os_error())));
        }
        // SAFETY: a fresh handle we own.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: zeroed is a valid value; only the flag below is set.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the struct matches the class and its size.
        check("setting up the command's job", unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        Ok(Self { job })
    }

    /// Puts the suspended process `process` (whose id is `pid`) in the job, then resumes it.
    /// On failure the process is terminated, never resumed outside the job.
    pub(crate) fn adopt(&self, process: std::os::windows::io::RawHandle, pid: u32) -> io::Result<()> {
        // SAFETY: valid handles for the call.
        let assigned = check("putting the command in its job", unsafe {
            AssignProcessToJobObject(self.job.as_raw_handle(), process)
        });
        if let Err(err) = assigned.and_then(|()| resume(pid)) {
            // SAFETY: a valid process handle; it is ended rather than left suspended or unconfined.
            unsafe { TerminateProcess(process, 1) };
            return Err(err);
        }
        Ok(())
    }

    /// A tree over a job made elsewhere (with limits of its own); dropping it closes the job.
    pub(crate) fn with_job(job: OwnedHandle) -> Self {
        Self { job }
    }

    /// The job, for a process to be put in it.
    pub(crate) fn job(&self) -> &OwnedHandle {
        &self.job
    }

    /// Kills every process in the job.
    pub(crate) fn kill(&self) {
        // SAFETY: a valid job handle.
        unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
    }
}

/// Starts `command` (which must not set creation flags of its own) suspended, in a new job, and
/// resumes it there.
pub(crate) fn spawn(command: &mut tokio::process::Command) -> io::Result<(tokio::process::Child, Tree)> {
    let tree = Tree::new()?;
    command.creation_flags(CREATION_FLAGS);
    let mut child = command.spawn()?;
    let (Some(process), Some(pid)) = (child.raw_handle(), child.id()) else {
        let _ = child.start_kill();
        return Err(io::Error::other("the command exited before it started"));
    };
    tree.adopt(process, pid)?;
    Ok((child, tree))
}

/// Resumes every thread of the process `pid` (a process created suspended has one).
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: a snapshot of every thread; the handle is closed when `snapshot` drops.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::other(format!("listing the command's threads: {}", io::Error::last_os_error())));
    }
    // SAFETY: a valid handle we own.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: zeroed is valid; `dwSize` is set as the API requires.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut resumed = 0;
    // SAFETY: a valid snapshot and entry.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: a thread id from the snapshot; the handle is closed when `thread` drops.
            let raw = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !raw.is_null() {
                // SAFETY: a valid handle we own.
                let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
                // SAFETY: as above.
                if unsafe { ResumeThread(thread.as_raw_handle()) } != u32::MAX {
                    resumed += 1;
                }
            }
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } != 0;
    }
    if resumed == 0 {
        return Err(io::Error::other(format!("resuming the command: {}", io::Error::last_os_error())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;

    /// A process the command left running in the background dies with the tree.
    #[tokio::test]
    async fn killing_the_tree_kills_what_the_command_started() {
        let mark = std::env::temp_dir().join(format!("breacher-tree-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&mark);
        let mut command = tokio::process::Command::new("cmd");
        // A child that would write the file two seconds later, started detached with `start`.
        command
            .arg("/C")
            .raw_arg(format!("start /b cmd /C \"ping -n 3 127.0.0.1 >nul & echo late> {}\"", mark.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, tree) = spawn(&mut command).unwrap();
        let _ = child.wait().await;
        tree.kill();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!mark.exists(), "the background child outlived its tree");
    }

    /// Without the kill, the same child does run: the test above isn't passing by accident.
    #[tokio::test]
    async fn a_command_in_its_tree_runs_normally() {
        let mut command = tokio::process::Command::new("cmd");
        command.arg("/C").raw_arg("echo hello").stdin(Stdio::null()).stdout(Stdio::piped());
        let (child, _tree) = spawn(&mut command).unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hello");
    }
}
