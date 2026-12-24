//! The Win32 side of the Windows sandbox (D-172): the AppContainer profile and its SID, the
//! workspace's ACL entry for it, and one Job Object per command. Every decision is made in
//! `winplan.rs`; this file only carries it out.

use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS,
    SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
    GetAppContainerFolderPath,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, FreeSid, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    JOB_OBJECT_LIMIT_PROCESS_TIME, JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
    JOB_OBJECT_UILIMIT_EXITWINDOWS, JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
    JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::winplan::{self, JobPlan};

// The flags `winplan` asks for are the real ones.
const _: () = {
    assert!(winplan::LIMIT_KILL_ON_JOB_CLOSE == JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
    assert!(winplan::LIMIT_DIE_ON_UNHANDLED_EXCEPTION == JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION);
    assert!(winplan::LIMIT_ACTIVE_PROCESS == JOB_OBJECT_LIMIT_ACTIVE_PROCESS);
    assert!(winplan::LIMIT_PROCESS_MEMORY == JOB_OBJECT_LIMIT_PROCESS_MEMORY);
    assert!(winplan::LIMIT_PROCESS_TIME == JOB_OBJECT_LIMIT_PROCESS_TIME);
};

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`: the profile is left from an earlier run.
const PROFILE_EXISTS: i32 = 0x8007_00B7_u32 as i32;

/// A NUL-terminated UTF-16 string.
pub(super) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn hresult(what: &str, hr: i32) -> io::Result<()> {
    if hr >= 0 { Ok(()) } else { Err(io::Error::other(format!("{what} failed (HRESULT {hr:#010x})"))) }
}

fn win32(what: &str, code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what}: {}", io::Error::from_raw_os_error(code as i32))))
    }
}

pub(super) fn check(what: &str, ok: i32) -> io::Result<()> {
    if ok != 0 { Ok(()) } else { Err(io::Error::other(format!("{what}: {}", io::Error::last_os_error()))) }
}

/// An AppContainer SID, freed with `FreeSid`.
struct Sid(PSID);

// SAFETY: the SID is written once by the OS and only read after that.
unsafe impl Send for Sid {}
// SAFETY: as above, it is never written again.
unsafe impl Sync for Sid {}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: allocated by CreateAppContainerProfile or DeriveAppContainerSidFromAppContainerName,
        // whose documented release is FreeSid.
        unsafe { FreeSid(self.0) };
    }
}

/// The live sandboxes on each profile in this process (see [`winplan::ProfileUsers`]). Held while
/// a profile is set up or taken down, so one can't be revoked while another is granting it.
static USERS: std::sync::Mutex<winplan::ProfileUsers> = std::sync::Mutex::new(winplan::ProfileUsers::new());

fn users() -> std::sync::MutexGuard<'static, winplan::ProfileUsers> {
    USERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One workspace's AppContainer: its profile, its SID, and the ACL entry giving it the
/// workspace. Dropping the last one on a workspace takes the entry off the workspace and
/// deletes the profile.
pub(crate) struct Container {
    key: String,
    name: Vec<u16>,
    sid: Sid,
    root: PathBuf,
    temp: PathBuf,
    cmd: String,
}

impl Container {
    /// Creates (or reuses) the profile for `root` and gives it full access to `root` and below.
    pub(crate) fn new(root: &Path) -> io::Result<Self> {
        let key = winplan::profile_name(root);
        let mut users = users();
        let name = wide(OsStr::new(&key));
        let display = wide(OsStr::new("Breacher sandbox"));
        let mut sid: PSID = null_mut();
        // SAFETY: valid NUL-terminated strings; no capabilities (count 0), so no network.
        let hr = unsafe {
            CreateAppContainerProfile(name.as_ptr(), display.as_ptr(), display.as_ptr(), null(), 0, &mut sid)
        };
        if hr == PROFILE_EXISTS {
            // SAFETY: as above; the out pointer receives a SID we free.
            hresult("finding the sandbox's AppContainer", unsafe {
                DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid)
            })?;
        } else {
            hresult("creating the sandbox's AppContainer", hr)?;
        }
        let sid = Sid(sid);
        let temp = folder(&sid)?.join("Temp");
        std::fs::create_dir_all(&temp)?;
        let container = Self { key, name, sid, root: root.to_path_buf(), temp, cmd: cmd_exe()? };
        // Only the first sandbox on this workspace grants it; the others share that grant.
        let granted = if users.join(&container.key) { container.set_access(root, GRANT_ACCESS) } else { Ok(()) };
        if let Err(err) = granted {
            // Unlocked first: dropping `container` leaves the count and takes back the grant.
            drop(users);
            return Err(err);
        }
        Ok(container)
    }

    /// The folder `TEMP` and `TMP` point at, the container's own.
    pub(crate) fn temp(&self) -> &Path {
        &self.temp
    }

    /// Adds (`GRANT_ACCESS`) or removes (`REVOKE_ACCESS`) the container's full, inherited access
    /// to `path`.
    fn set_access(&self, path: &Path, mode: i32) -> io::Result<()> {
        let path = wide(path.as_os_str());
        let mut old: *mut ACL = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: valid path; out pointers are ours, the descriptor freed below with LocalFree.
        win32("reading the workspace's permissions", unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut old,
                null_mut(),
                &mut descriptor,
            )
        })?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: mode,
            grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: self.sid.0.cast(),
            },
        };
        let mut new: *mut ACL = null_mut();
        // SAFETY: one entry; `old` points into `descriptor`, still alive here.
        let merged = unsafe { SetEntriesInAclW(1, &entry, old, &mut new) };
        // SAFETY: allocated by GetNamedSecurityInfoW.
        unsafe { LocalFree(descriptor) };
        win32("changing the workspace's permissions", merged)?;
        // SAFETY: `new` is a valid ACL from SetEntriesInAclW, freed right after.
        let set = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new,
                null(),
            )
        };
        // SAFETY: allocated by SetEntriesInAclW.
        unsafe { LocalFree(new.cast()) };
        win32("setting the workspace's permissions", set)
    }

    /// Starts `command` in `cmd.exe` in `cwd`, inside the container and a new Job Object with
    /// the limits for `limit`. The process starts suspended and is resumed only once it is in
    /// the job, so nothing it starts escapes the job.
    pub(crate) fn spawn(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
        limit: Duration,
    ) -> io::Result<Confined> {
        let mut line: Vec<u16> = wide(OsStr::new(&winplan::shell_line(&self.cmd, command).map_err(io::Error::other)?));
        let env = winplan::env_block(env).map_err(io::Error::other)?;
        let job = job(JobPlan::for_limit(limit))?;

        let (stdin_read, stdin_write) = pipe()?;
        let (stdout_read, stdout_write) = pipe()?;
        let (stderr_read, stderr_write) = pipe()?;
        for parent_end in [&stdin_write, &stdout_read, &stderr_read] {
            // SAFETY: a handle we own.
            check("keeping a pipe from the command", unsafe {
                SetHandleInformation(parent_end.as_raw_handle(), HANDLE_FLAG_INHERIT, 0)
            })?;
        }
        drop(stdin_write);

        let mut capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: self.sid.0,
            Capabilities: null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        let inherited: [HANDLE; 3] =
            [stdin_read.as_raw_handle(), stdout_write.as_raw_handle(), stderr_write.as_raw_handle()];
        let attributes = Attributes::new(2)?;
        attributes.set(
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            (&raw mut capabilities).cast(),
            size_of::<SECURITY_CAPABILITIES>(),
        )?;
        attributes.set(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherited.as_ptr().cast(),
            size_of_val(&inherited),
        )?;

        // SAFETY: zeroed is a valid STARTUPINFOEXW; the fields that matter are set below.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = inherited[0];
        startup.StartupInfo.hStdOutput = inherited[1];
        startup.StartupInfo.hStdError = inherited[2];
        startup.lpAttributeList = attributes.list();
        // SAFETY: zeroed is a valid PROCESS_INFORMATION for an out parameter.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let cwd = wide(crate::winplan::plain_dir(cwd).as_os_str());
        // SAFETY: every pointer is valid for the call; `line` is mutable as CreateProcessW requires;
        // only the three handles in the attribute list are inherited.
        check("starting the command", unsafe {
            CreateProcessW(
                null(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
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
        let assigned = check("putting the command in its job", unsafe {
            AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle())
        });
        if let Err(err) = assigned {
            // SAFETY: the suspended process never ran; end it rather than resume it outside the job.
            unsafe { TerminateProcess(process.as_raw_handle(), 1) };
            return Err(err);
        }
        // SAFETY: the thread handle is valid; the process was created suspended.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            let err = io::Error::other(format!("resuming the command: {}", io::Error::last_os_error()));
            // SAFETY: valid job handle; ends the suspended process.
            unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
            return Err(err);
        }
        drop((stdin_read, stdout_write, stderr_write, thread));
        let reader = |handle: OwnedHandle| Some(tokio::fs::File::from_std(File::from(handle)));
        Ok(Confined {
            job: Arc::new(job),
            process: Arc::new(process),
            stdout: reader(stdout_read),
            stderr: reader(stderr_read),
        })
    }

    /// Starts `cmd.exe` on a pseudo console in `cwd`, inside the container and a new Job Object
    /// with the commands' limits but no CPU time limit (the terminal is the user's, D-183).
    pub(crate) fn spawn_terminal(
        &self,
        cwd: &Path,
        env: &[(String, String)],
        size: super::pty::Size,
    ) -> io::Result<(super::pty::Session, super::tree::Tree)> {
        let env = winplan::env_block(env).map_err(io::Error::other)?;
        let job = job(JobPlan::for_terminal())?;
        let line = format!("{} /d /k", winplan::quote_arg(&self.cmd).map_err(io::Error::other)?);
        let session = super::pty::spawn(&line, cwd, &env, size, &job, Some(self.sid.0))?;
        Ok((session, super::tree::Tree::with_job(job)))
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        // Held to the end, so another sandbox on this workspace can't grant it meanwhile.
        let mut users = users();
        if !users.leave(&self.key) {
            return;
        }
        if let Err(err) = self.set_access(&self.root.clone(), REVOKE_ACCESS) {
            tracing::warn!("the sandbox's access to {} was not taken back: {err}", self.root.display());
        }
        // SAFETY: a valid NUL-terminated name.
        if let Err(err) =
            hresult("deleting the sandbox's AppContainer", unsafe { DeleteAppContainerProfile(self.name.as_ptr()) })
        {
            tracing::warn!("{err}");
        }
    }
}

/// A command running in the container. Dropping it closes its job, which kills every process
/// in it (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
pub(crate) struct Confined {
    job: Arc<OwnedHandle>,
    process: Arc<OwnedHandle>,
    /// The command's stdout, until taken.
    pub(crate) stdout: Option<tokio::fs::File>,
    /// The command's stderr, until taken.
    pub(crate) stderr: Option<tokio::fs::File>,
}

impl Confined {
    /// Waits for the shell to exit and returns its exit code.
    pub(crate) async fn wait(&self) -> io::Result<Option<i32>> {
        let process = Arc::clone(&self.process);
        tokio::task::spawn_blocking(move || {
            let handle = process.as_raw_handle();
            // SAFETY: the handle stays open while `process` is held here.
            if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
            let mut code = 0u32;
            // SAFETY: as above.
            check("reading the exit code", unsafe { GetExitCodeProcess(handle, &mut code) })?;
            Ok(Some(code as i32))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Kills every process in the job.
    pub(crate) fn kill(&self) {
        // SAFETY: a valid job handle.
        unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
    }
}

/// A Job Object with `plan`'s limits and every UI restriction (no other desktop, clipboard,
/// global atoms, display settings, system parameters, logoff, or other processes' windows).
fn job(plan: JobPlan) -> io::Result<OwnedHandle> {
    // SAFETY: no attributes, no name.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::other(format!("creating the command's job: {}", io::Error::last_os_error())));
    }
    // SAFETY: a fresh handle we own.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: zeroed is valid; the limits we ask for are set below.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = plan.flags;
    limits.BasicLimitInformation.ActiveProcessLimit = plan.active_processes;
    limits.BasicLimitInformation.PerProcessUserTimeLimit = plan.process_time_100ns;
    limits.ProcessMemoryLimit = usize::try_from(plan.process_memory).unwrap_or(usize::MAX);
    // SAFETY: the struct matches the class and its size.
    check("limiting the command's job", unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    };
    // SAFETY: as above.
    check("restricting the command's job", unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicUIRestrictions,
            (&raw const ui).cast(),
            size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
        )
    })?;
    Ok(job)
}

/// An anonymous pipe whose two ends are inheritable (the parent's end is made not so after).
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: out pointers are ours.
    check("creating a pipe", unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) })?;
    // SAFETY: CreatePipe succeeded; both handles are ours.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
}

/// A process-thread attribute list, deleted on drop.
pub(super) struct Attributes(Vec<u8>);

impl Attributes {
    pub(super) fn new(count: u32) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: the documented size query: a null list fails and fills in `size`.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        let mut buffer = vec![0u8; size];
        // SAFETY: the buffer has the size asked for.
        check("preparing the command's attributes", unsafe {
            InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), count, 0, &mut size)
        })?;
        Ok(Self(buffer))
    }

    pub(super) fn list(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_ptr().cast_mut().cast()
    }

    /// Sets one attribute; `value` must outlive the CreateProcessW call.
    pub(super) fn set(&self, attribute: usize, value: *const c_void, size: usize) -> io::Result<()> {
        // SAFETY: an initialised list; the caller keeps `value` alive until the process starts.
        check("setting the command's attributes", unsafe {
            UpdateProcThreadAttribute(self.list(), 0, attribute, value, size, null_mut(), null())
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

/// The container's own folder (`%LOCALAPPDATA%\Packages\<profile>\AC`).
fn folder(sid: &Sid) -> io::Result<PathBuf> {
    let mut text: *mut u16 = null_mut();
    // SAFETY: valid SID; the string is freed with LocalFree.
    check("naming the sandbox's AppContainer", unsafe { ConvertSidToStringSidW(sid.0, &mut text) })?;
    let mut path: *mut u16 = null_mut();
    // SAFETY: `text` is a valid NUL-terminated SID string.
    let hr = unsafe { GetAppContainerFolderPath(text, &mut path) };
    // SAFETY: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(text.cast()) };
    hresult("finding the sandbox's AppContainer folder", hr)?;
    // SAFETY: a NUL-terminated string from the OS, freed right after with CoTaskMemFree.
    let folder = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        let folder = std::ffi::OsString::from_wide(std::slice::from_raw_parts(path, len));
        CoTaskMemFree(path.cast());
        folder
    };
    Ok(PathBuf::from(folder))
}

/// `%SystemRoot%\System32\cmd.exe`, from the OS rather than `PATH`.
fn cmd_exe() -> io::Result<String> {
    let mut buffer = [0u16; 512];
    // SAFETY: the buffer and its length match.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(io::Error::other(format!("finding the system folder: {}", io::Error::last_os_error())));
    }
    let system = String::from_utf16(&buffer[..len]).map_err(io::Error::other)?;
    Ok(format!("{system}\\cmd.exe"))
}
