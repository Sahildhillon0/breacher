//! A pseudo console (ConPTY) and a shell on it, for the `ctrl+t` terminal on Windows (D-183):
//! the user's shell in This directory, and `cmd.exe` inside the AppContainer in the Windows
//! sandbox. The shell is created suspended, put in a Job Object, and only then resumed, so it
//! and everything it starts end together.
//!
//! The console host (`conhost.exe`) that `CreatePseudoConsole` starts is this process's child,
//! outside the job and the container: it only turns the console's screen into the bytes read
//! here. Its output pipe reaches end-of-file only once the pseudo console is closed, so the
//! reader of [`Session::output`] must keep reading while [`Session::close`] runs (on older
//! Windows, closing waits until the output is drained).

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Security::{SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, WaitForSingleObject,
};

use super::container::{Attributes, check, wide};

/// A terminal's size in character cells.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Size {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
}

impl Size {
    fn coord(self) -> COORD {
        // ConPTY refuses a zero side; a COORD side is an i16.
        let side = |n: u16| i16::try_from(n.max(1)).unwrap_or(i16::MAX);
        COORD { X: side(self.cols), Y: side(self.rows) }
    }
}

/// The pseudo console, closed once (by [`Session::close`] or on drop).
struct Console(Mutex<Option<HPCON>>);

impl Console {
    fn close(&self) {
        let taken = self.0.lock().ok().and_then(|mut console| console.take());
        if let Some(console) = taken {
            // SAFETY: a pseudo console from CreatePseudoConsole, closed only here, once.
            unsafe { ClosePseudoConsole(console) };
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.close();
    }
}

/// A shell on a pseudo console: its input, its output, the process, and the console.
pub(crate) struct Session {
    console: Console,
    process: OwnedHandle,
    pid: u32,
    /// What is typed into the terminal.
    pub(crate) input: Option<File>,
    /// What the console shows, as VT sequences.
    pub(crate) output: Option<File>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("pid", &self.pid).finish_non_exhaustive()
    }
}

impl Session {
    /// The shell's process id.
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Changes the console's size.
    pub(crate) fn resize(&self, size: Size) -> io::Result<()> {
        let console = self.console.0.lock().map_err(|_| io::Error::other("the terminal broke"))?;
        let Some(console) = *console else { return Err(io::Error::other("the terminal has ended")) };
        // SAFETY: a live pseudo console (the lock keeps it from being closed meanwhile).
        let hr = unsafe { ResizePseudoConsole(console, size.coord()) };
        if hr >= 0 { Ok(()) } else { Err(io::Error::other(format!("resizing the terminal (HRESULT {hr:#010x})"))) }
    }

    /// Waits up to `ms` for the shell to exit; its exit code once it has.
    pub(crate) fn wait(&self, ms: u32) -> io::Result<Option<u32>> {
        // SAFETY: a process handle we own.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: as above.
                check("reading the shell's exit code", unsafe {
                    GetExitCodeProcess(self.process.as_raw_handle(), &mut code)
                })?;
                Ok(Some(code))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Closes the pseudo console, which ends the output once it is drained. Blocks while
    /// output is unread on older Windows: call it with a reader still reading.
    pub(crate) fn close(&self) {
        self.console.close();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.input.take());
        self.console.close();
    }
}

/// A pipe neither of whose ends can be inherited (the pseudo console duplicates its own).
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 0,
    };
    let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: out pointers are ours.
    check("creating a pipe", unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) })?;
    // SAFETY: CreatePipe succeeded; both handles are ours.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
}

/// Starts `line` (a whole command line) on a new pseudo console of `size`, in `cwd`, with the
/// environment block `env`, and puts it in `job` before it runs. With `container`, the shell
/// runs in that AppContainer (its SID; no capabilities).
pub(crate) fn spawn(
    line: &str,
    cwd: &Path,
    env: &[u16],
    size: Size,
    job: &OwnedHandle,
    container: Option<*mut std::ffi::c_void>,
) -> io::Result<Session> {
    let (input_read, input_write) = pipe()?;
    let (output_read, output_write) = pipe()?;
    let mut console: HPCON = 0;
    // SAFETY: valid pipe handles; the out pointer is ours.
    let hr = unsafe {
        CreatePseudoConsole(size.coord(), input_read.as_raw_handle(), output_write.as_raw_handle(), 0, &mut console)
    };
    if hr < 0 {
        return Err(io::Error::other(format!("creating the terminal (HRESULT {hr:#010x})")));
    }
    let console = Console(Mutex::new(Some(console)));
    // The console host has its own copies.
    drop((input_read, output_write));
    // Moved here so that, when the shell can't start, our ends close before the console does: on
    // older Windows closing it waits for its output to be read.
    let (input_write, output_read) = (input_write, output_read);

    let mut capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: container.unwrap_or(null_mut()),
        Capabilities: null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let attributes = Attributes::new(if container.is_some() { 2 } else { 1 })?;
    let hpcon = console.0.lock().ok().and_then(|c| *c).unwrap_or_default();
    // The attribute's value is the HPCON itself, not a pointer to it.
    attributes.set(
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
        hpcon as *const std::ffi::c_void,
        size_of::<HPCON>(),
    )?;
    if container.is_some() {
        attributes.set(
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            (&raw mut capabilities).cast(),
            size_of::<SECURITY_CAPABILITIES>(),
        )?;
    }
    // SAFETY: zeroed is a valid STARTUPINFOEXW; the fields that matter are set below.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // No standard handles of ours: the shell's are the pseudo console's.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = attributes.list();
    let mut line = wide(OsStr::new(line));
    let cwd = wide(crate::winplan::plain_dir(cwd).as_os_str());
    // SAFETY: zeroed is a valid PROCESS_INFORMATION for an out parameter.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is valid for the call; `line` is mutable as CreateProcessW requires;
    // nothing is inherited.
    check("starting the shell", unsafe {
        CreateProcessW(
            null(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        )
    })?;
    // SAFETY: CreateProcessW succeeded, so both handles are ours to close.
    let (process, thread) =
        unsafe { (OwnedHandle::from_raw_handle(info.hProcess), OwnedHandle::from_raw_handle(info.hThread)) };
    // SAFETY: valid handles.
    let placed = check("putting the shell in its job", unsafe {
        windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle())
    });
    // SAFETY: the thread handle is valid; the process was created suspended.
    let resumed = placed.and_then(|()| {
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            Err(io::Error::other(format!("resuming the shell: {}", io::Error::last_os_error())))
        } else {
            Ok(())
        }
    });
    if let Err(err) = resumed {
        // SAFETY: a valid process handle; never left running outside its job.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(err);
    }
    Ok(Session {
        console,
        process,
        pid: info.dwProcessId,
        input: Some(File::from(input_write)),
        output: Some(File::from(output_read)),
    })
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    use super::*;

    fn handles() -> u32 {
        let mut count = 0;
        // SAFETY: this process's own handle; the out pointer is ours.
        assert_ne!(unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }, 0);
        count
    }

    #[test]
    fn a_shell_that_cannot_start_leaves_no_console_behind() {
        let tree = super::super::tree::Tree::new().unwrap();
        let before = handles();
        for _ in 0..40 {
            let started = spawn(
                "C:\\breacher-no-such-shell.exe",
                &std::env::temp_dir(),
                &[0, 0],
                Size { cols: 80, rows: 24 },
                tree.job(),
                None,
            );
            assert!(started.is_err());
        }
        // Each console holds several; other tests running meanwhile account for a few.
        let after = handles();
        assert!(after < before + 60, "{before} handles became {after}");
    }
}
