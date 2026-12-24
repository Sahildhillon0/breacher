//! A backend that works directly in a directory on the host, with **no isolation**.
//!
//! The user picks it at start-up ("work in this directory", D-039): reads, writes and listings
//! touch the real files under the root, and commands run in a real shell with the root as their
//! working directory. Paths still can't leave the root (`..`, absolute paths and symlinks that
//! point outside are refused), but a command can do anything the user can, so the controller's
//! approval prompt is the only guard. [`SandboxCapabilities::isolated`] is `false`, and the TUI
//! says so.
//!
//! Background jobs are real host processes with the same limits as in the sandbox (how many run
//! at once, a time limit, the last part of their output). On Unix each job, and each foreground
//! command, is its own process group, and ending it kills the group; a process that leaves the
//! group (`setsid`) escapes, which is one more way this mode isn't isolated. On Windows it is a
//! Job Object of its own (D-182), which nothing it starts can leave.
//!
//! A foreground command ends with everything it started, whether it finishes, hits its limit or is
//! interrupted (see `foreground.rs`): what should outlive it is a background job. On Unix its
//! group isn't the terminal's foreground one, so a program that asks for a password on `/dev/tty`
//! stops there until the time limit instead of taking the keys typed into Breacher.
//!
//! Patches replace the file at once (a new file beside it, renamed over it, with its mode kept),
//! and never through a symbolic link. Checkpoints (undo) live in a store on the host (see
//! `checkpoint/`), outside the directory.
//!
//! Language servers (#8) are host processes too, one per language, in the root, in a process
//! group of their own that ends with the sandbox, and without the hidden variables; see
//! [`crate::lsp`]. They run the project's build scripts, which is as much as anything here can.
//!
//! The user's terminal (`ctrl+t`) is the user's own shell in the root, on a PTY (a ConPTY on
//! Windows); see `host_terminal.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::broadcast;

use breacher_contracts::{
    ActionId, CheckpointId, DirEntry, Edit, JobId, NetworkAccess, Observation, OpenService, OpenTerminal, Outcome,
    Protection, ProtectionKind, Sandbox, SandboxAction, SandboxActionKind, SandboxCapabilities, SandboxError,
    SandboxEvent, ServiceSpec, TerminalSize, WorkspaceDiff,
};

use crate::JobLimits;
use crate::checkpoint::{CheckpointConfig, Checkpoints};
use crate::group::{self, Group, Leash};
#[cfg(unix)]
use crate::host_terminal as term;
use crate::job::{End, Handles, Job, Table, Tail, no_such_job};
use crate::lsp::{Files, Lsp, LspConfig, Spawn, Transport, on_path};
#[cfg(windows)]
use crate::windows::terminal as term;

/// The time limit when the action asks for none.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// The most time any one command gets, whatever it asks for.
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(600);
/// The largest file `ReadFile` returns.
const READ_CAP: u64 = 1024 * 1024;
/// How long a finished shell's pipes may stay open before its leftovers are killed.
pub(crate) const LINGER: Duration = Duration::from_millis(250);
/// How long the output readers get once a command has been killed.
pub(crate) const DRAIN: Duration = Duration::from_secs(2);

/// Settings for [`HostSandbox`]. The harness fills them in; this module reads no config.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// The directory to work in. Every path is relative to it.
    pub root: PathBuf,
    /// Environment variables commands and the terminal must not see (secrets the harness
    /// itself reads).
    pub hidden_env: Vec<String>,
    /// Limits on background jobs.
    pub jobs: JobLimits,
    /// The user's shell for the terminal (the harness passes `$SHELL`); `/bin/sh` without one, and
    /// on Windows Windows PowerShell unless it names a Windows program.
    pub shell: Option<PathBuf>,
    /// Where checkpoints (undo) are kept; `None` for none.
    pub checkpoints: Option<CheckpointConfig>,
    /// Language servers: the commands to use instead of the defaults and the time limits.
    pub lsp: LspConfig,
}

/// Works on the real files under one host directory. Not isolated.
#[derive(Debug)]
pub struct HostSandbox {
    /// Canonical, so containment checks compare like with like.
    root: PathBuf,
    hidden_env: Vec<String>,
    job_limits: JobLimits,
    jobs: Mutex<Table>,
    /// The group of each running job (its process group on Unix, its Job Object on Windows),
    /// so dropping the sandbox can kill them at once, even when the runtime is shutting down
    /// and no task runs again.
    running: Groups,
    events: broadcast::Sender<SandboxEvent>,
    /// The shell the terminal runs.
    shell: Option<PathBuf>,
    /// The open terminal, if any.
    terminal: term::Slot,
    /// The open services.
    services: crate::host_service::Slot,
    checkpoints: Option<Checkpoints>,
    /// Numbers temporary files.
    temp: std::sync::atomic::AtomicU64,
    /// Paths file actions must not change (#5). Commands can: nothing here is mounted.
    protected: Mutex<crate::protect::Rules>,
    /// The language servers, started when first asked.
    lsp: Lsp,
    repo_map: crate::repomap::Cache,
}

/// The running jobs' groups, by job.
type Groups = Arc<Mutex<HashMap<JobId, Arc<Group>>>>;

impl Drop for HostSandbox {
    /// The session is over: its jobs end with it. The groups are killed here, synchronously:
    /// when the app quits, the runtime drops the jobs' tasks without running them again, and
    /// `kill_on_drop` alone would kill only each shell, not what it started.
    fn drop(&mut self) {
        if let Ok(jobs) = self.jobs.lock() {
            jobs.stop_all();
        }
        let groups: Vec<Arc<Group>> =
            self.running.lock().map(|running| running.values().cloned().collect()).unwrap_or_default();
        groups.iter().for_each(|group| group.kill());
        term::end_now(&self.terminal);
        crate::host_service::end_now(&self.services);
    }
}

impl HostSandbox {
    /// A backend rooted at `config.root`, which must be an existing directory.
    pub fn new(config: HostConfig) -> Result<Self, SandboxError> {
        let root = config
            .root
            .canonicalize()
            .map_err(|err| SandboxError::Unavailable(format!("{}: {err}", config.root.display())))?;
        if !root.is_dir() {
            return Err(SandboxError::Unavailable(format!("{} is not a directory", root.display())));
        }
        let jobs = Table::new(config.jobs.max_running as usize, config.jobs.output_cap as usize, "");
        let checkpoints = config.checkpoints.as_ref().map(|c| Checkpoints::new(&root, c)).transpose()?;
        let spawner = HostSpawn { root: root.clone(), hidden_env: config.hidden_env.clone() };
        let lsp = Lsp::new(root.clone(), config.lsp, Box::new(spawner));
        Ok(Self {
            root,
            hidden_env: config.hidden_env,
            job_limits: config.jobs,
            jobs: Mutex::new(jobs),
            running: Groups::default(),
            events: broadcast::channel(crate::events::CAPACITY).0,
            shell: config.shell,
            terminal: term::Slot::default(),
            services: crate::host_service::Slot::default(),
            checkpoints,
            temp: std::sync::atomic::AtomicU64::new(0),
            protected: Mutex::default(),
            lsp,
            repo_map: crate::repomap::Cache::default(),
        })
    }

    /// Why a file action on `path` must not run: it is protected (#5).
    fn refused(&self, path: &str) -> Option<String> {
        self.protected.lock().unwrap_or_else(std::sync::PoisonError::into_inner).refuse(&self.root, path)
    }

    /// The host path for a workspace-relative, `/`-separated path, if it stays inside the root.
    pub(crate) fn resolve(&self, path: &str) -> Option<PathBuf> {
        if path.starts_with('/') || path.starts_with('\\') {
            return None;
        }
        let mut resolved = self.root.clone();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => return None,
                // A backslash or colon could smuggle in a parent, a drive or a stream on Windows.
                part if part.contains(['\\', ':']) => return None,
                part => resolved.push(part),
            }
        }
        self.contains(&resolved).then_some(resolved)
    }

    /// Whether `path` really is under the root once symlinks are followed: the deepest part of
    /// it that exists must resolve inside. A link that can't be followed doesn't: writing through
    /// one whose target is missing would create that target, wherever it is.
    fn contains(&self, path: &Path) -> bool {
        let mut probe = path;
        loop {
            match probe.canonicalize() {
                Ok(real) => return real.starts_with(&self.root),
                Err(_) if crate::protect::is_link(probe) => return false,
                Err(_) => match probe.parent() {
                    Some(parent) => probe = parent,
                    None => return false,
                },
            }
        }
    }

    async fn read(&self, path: &Path) -> Outcome {
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.is_dir() => return failed("that is a directory"),
            Ok(meta) if meta.len() > READ_CAP => {
                return failed(format!("the file is too large to read ({} bytes, limit {READ_CAP})", meta.len()));
            }
            Ok(_) => {}
            Err(err) => return failed(io_words(&err)),
        }
        match tokio::fs::read(path).await {
            Ok(bytes) => {
                let hash = crate::patch::hash(&bytes);
                match String::from_utf8(bytes) {
                    Ok(content) => Outcome::File { content, hash },
                    Err(_) => failed("the file is not UTF-8 text"),
                }
            }
            Err(err) => failed(io_words(&err)),
        }
    }

    /// Applies a patch: never through a symbolic link, all edits or none, and the file replaced
    /// at once with its mode kept.
    async fn patch(&self, path: &Path, shown: &str, edits: &[Edit], expected: &str) -> Outcome {
        let before = match tokio::fs::symlink_metadata(path).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                return failed("that is a symbolic link, which a patch doesn't follow: patch the file it points to");
            }
            Ok(meta) if !meta.is_file() => return failed("that is not a regular file"),
            Ok(meta) if meta.len() > READ_CAP => {
                return failed(format!("the file is too large to patch ({} bytes, limit {READ_CAP})", meta.len()));
            }
            Ok(meta) => meta,
            Err(err) => return failed(io_words(&err)),
        };
        let old = match tokio::fs::read(path).await {
            Ok(old) => old,
            Err(err) => return failed(io_words(&err)),
        };
        let new = match crate::patch::apply(&old, edits, expected) {
            Ok(new) => new,
            Err(why) => return failed(why),
        };
        let Some(parent) = path.parent() else { return failed("that is the workspace root") };
        let n = self.temp.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = parent.join(format!(".breacher-patch-{}-{n}", std::process::id()));
        let replaced = async {
            // `create_new` never opens an existing file or follows a link.
            let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&temp).await?;
            tokio::io::AsyncWriteExt::write_all(&mut file, &new).await?;
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            drop(file);
            tokio::fs::set_permissions(&temp, before.permissions()).await?;
            // The file must still be the one read: not changed or swapped meanwhile.
            let now = tokio::fs::symlink_metadata(path).await?;
            if now.file_type().is_symlink()
                || now.len() != before.len()
                || now.modified().ok() != before.modified().ok()
            {
                return Err(std::io::Error::other(
                    "the file changed while it was being patched, so nothing was changed",
                ));
            }
            tokio::fs::rename(&temp, path).await
        };
        if let Err(err) = replaced.await {
            let _ = tokio::fs::remove_file(&temp).await;
            return failed(io_words(&err));
        }
        Outcome::Patched { diff: crate::patch::unified(shown, &old, &new), hash: crate::patch::hash(&new) }
    }

    fn checkpoints(&self) -> Result<&Checkpoints, SandboxError> {
        self.checkpoints.as_ref().ok_or_else(|| SandboxError::Unsupported("checkpoints are off".into()))
    }

    async fn write(&self, path: &Path, content: String) -> Outcome {
        if path == self.root {
            return failed("that is the workspace root");
        }
        if let Some(parent) = path.parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                return failed(io_words(&err));
            }
        }
        let bytes = content.len() as u64;
        match tokio::fs::write(path, content).await {
            Ok(()) => Outcome::Written { bytes },
            Err(err) => failed(io_words(&err)),
        }
    }

    async fn list(&self, path: &Path) -> Outcome {
        let mut dir = match tokio::fs::read_dir(path).await {
            Ok(dir) => dir,
            Err(err) => return failed(io_words(&err)),
        };
        let mut entries = Vec::new();
        loop {
            match dir.next_entry().await {
                Ok(Some(entry)) => {
                    // Follows symlinks, so a link to a directory lists as one.
                    let meta = tokio::fs::metadata(entry.path()).await.ok();
                    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                    entries.push(DirEntry {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        is_dir,
                        size: meta.filter(|_| !is_dir).map(|m| m.len()),
                    });
                }
                Ok(None) => break,
                Err(err) => return failed(io_words(&err)),
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Outcome::Listing { entries }
    }

    /// Starts `command` as a background job in `cwd`.
    fn start_job(&self, command: &str, cwd: &Path, timeout_ms: Option<u64>) -> Outcome {
        if !cwd.is_dir() {
            return failed("the working directory doesn't exist");
        }
        // Before it takes a place among the running jobs.
        let mut shell = match shell(command) {
            Ok(shell) => shell,
            Err(why) => return failed(why),
        };
        let (job, handles) =
            match self.jobs.lock().map_err(|_| "jobs unavailable".to_string()).and_then(|mut t| t.add()) {
                Ok(added) => added,
                Err(message) => return Outcome::Failed { message },
            };
        let limits = &self.job_limits;
        let limit = timeout_ms.map_or(limits.default_timeout, Duration::from_millis).min(limits.max_timeout);
        shell.current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        for name in &self.hidden_env {
            shell.env_remove(name);
        }
        let id = job.id.clone();
        let events = self.events.clone();
        let running = Arc::clone(&self.running);
        tokio::spawn(async move {
            let event = run_job(job, handles, shell, limit, running).await;
            let _ = events.send(event);
        });
        Outcome::Started { job: id }
    }

    /// Answers `JobStatus` (`tail_bytes: None`) or `JobOutput`.
    fn answer(&self, id: &JobId, tail_bytes: Option<u64>) -> Outcome {
        match self.jobs.lock() {
            Ok(jobs) => jobs.answer(id, tail_bytes),
            Err(_) => failed("jobs unavailable"),
        }
    }

    /// Stops a job and says how it ended.
    async fn stop_job(&self, id: &JobId) -> Outcome {
        let Some(job) = self.jobs.lock().ok().and_then(|jobs| jobs.find(id)) else { return no_such_job(id) };
        job.stop();
        job.wait().await;
        Outcome::Text { content: job.status() }
    }

    async fn exec(
        &self,
        id: ActionId,
        command: &str,
        cwd: &Path,
        timeout_ms: Option<u64>,
    ) -> Result<Observation, SandboxError> {
        if !cwd.is_dir() {
            return Ok(Observation::failed(id, "the working directory doesn't exist"));
        }
        let limit = timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis).min(MAX_TIMEOUT);
        let mut shell = match shell(command) {
            Ok(shell) => shell,
            Err(why) => return Ok(Observation::failed(id, why)),
        };
        shell.current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        for name in &self.hidden_env {
            shell.env_remove(name);
        }
        let (mut child, group) = match group::spawn(&mut shell) {
            Ok(spawned) => spawned,
            Err(err) => return Ok(Observation::failed(id, format!("couldn't start the shell: {err}"))),
        };
        // An interrupt drops this future, and with it everything the command started.
        let mut leash = Leash::new(group);
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(SandboxError::Other("the command's output wasn't captured".into()));
        };
        let exited = async { child.wait().await.map(|status| status.code()) };
        crate::foreground::attend(id, limit, (stdout, stderr), exited, || leash.kill()).await
    }
}

/// Starts language servers on the host, in the root, each in a process group of its own.
struct HostSpawn {
    root: PathBuf,
    hidden_env: Vec<String>,
}

/// A language server: ending it kills its group.
struct HostServer(Child, Group);

impl Drop for HostServer {
    fn drop(&mut self) {
        self.1.kill();
        let _ = self.0.start_kill();
    }
}

#[async_trait]
impl Spawn for HostSpawn {
    fn installed(&self, program: &str) -> bool {
        program_file(program).is_some()
    }

    async fn spawn(&self, command: &[String]) -> Result<Transport, String> {
        let (program, args) = command.split_first().ok_or("the command is empty")?;
        let program = program_file(program).ok_or("the program was not found")?;
        let mut server = Command::new(program);
        server
            .args(args)
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for name in &self.hidden_env {
            server.env_remove(name);
        }
        let (mut child, group) = group::spawn(&mut server).map_err(|err| err.to_string())?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("its pipes were not opened".into());
        };
        Ok(Transport { reader: Box::new(stdout), writer: Box::new(stdin), guard: Box::new(HostServer(child, group)) })
    }
}

/// Reads the files the language servers are given, confined to the root like every action.
struct HostFiles<'a>(&'a HostSandbox);

#[async_trait]
impl Files for HostFiles<'_> {
    async fn read(&self, path: &str) -> Result<String, String> {
        let Some(resolved) = self.0.resolve(path) else { return Err("path is outside the workspace".into()) };
        match self.0.read(&resolved).await {
            Outcome::File { content, .. } => Ok(content),
            Outcome::Failed { message } => Err(message),
            _ => Err("the file could not be read".into()),
        }
    }
}

#[async_trait]
impl crate::repomap::Tree for HostFiles<'_> {
    async fn list(&self, dir: &str) -> Option<Vec<DirEntry>> {
        let resolved = self.0.resolve(dir)?;
        match self.0.list(&resolved).await {
            Outcome::Listing { entries } => Some(entries),
            _ => None,
        }
    }

    async fn read(&self, path: &str) -> Option<String> {
        Files::read(self, path).await.ok()
    }
}

/// What to start for a language server's `program`; `None` when it isn't installed. On Windows
/// the file itself: `CreateProcess` finds a bare name only as an `.exe`, and npm's are `.cmd`.
fn program_file(program: &str) -> Option<PathBuf> {
    if !on_path(program) {
        return None;
    }
    #[cfg(windows)]
    {
        crate::winplan::program_file(program, &std::env::var_os("PATH").unwrap_or_default())
    }
    #[cfg(not(windows))]
    {
        Some(program.into())
    }
}

/// The platform shell running `command`, or why it can't run it.
fn shell(command: &str) -> Result<Command, String> {
    #[cfg(windows)]
    {
        let mut shell = Command::new("cmd");
        // `cmd` parses its own command line; quoting it as one argument would change it.
        shell.raw_arg(crate::winplan::shell_args(command)?);
        Ok(shell)
    }
    #[cfg(not(windows))]
    {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(command);
        Ok(shell)
    }
}

/// Runs a background job to its end: the shell exits (its leftovers get [`LINGER`]), the time
/// limit passes, or it is stopped. Returns its `JobFinished`.
async fn run_job(
    job: Arc<Job>,
    handles: Handles,
    mut shell: Command,
    limit: Duration,
    running: Groups,
) -> SandboxEvent {
    let started = Instant::now();
    let Handles { mut stop, done } = handles;
    let (mut child, group) = match group::spawn(&mut shell) {
        Ok(spawned) => spawned,
        Err(err) => {
            return job.finish(done, End::Failed(format!("couldn't start the shell: {err}")), started.elapsed());
        }
    };
    let group = Arc::new(group);
    if let Ok(mut running) = running.lock() {
        running.insert(job.id.clone(), Arc::clone(&group));
    }
    let out = tokio::spawn(keep_last(child.stdout.take(), Arc::clone(&job.stdout)));
    let err = tokio::spawn(keep_last(child.stderr.take(), Arc::clone(&job.stderr)));
    let aborts = [out.abort_handle(), err.abort_handle()];
    let collect = async {
        let _ = (out.await, err.await);
    };
    tokio::pin!(collect);
    let end = tokio::select! {
        status = child.wait() => End::Exited(status.ok().and_then(|status| status.code())),
        _ = tokio::time::sleep(limit) => End::TimedOut,
        _ = &mut stop => End::Stopped,
    };
    let mut drained = false;
    if matches!(end, End::Exited(_)) {
        drained = tokio::time::timeout(LINGER, &mut collect).await.is_ok();
    }
    group.kill();
    let _ = child.start_kill();
    let _ = child.wait().await;
    if let Ok(mut running) = running.lock() {
        running.remove(&job.id);
    }
    if !drained && tokio::time::timeout(DRAIN, &mut collect).await.is_err() {
        aborts.iter().for_each(|task| task.abort());
    }
    job.finish(done, end, started.elapsed())
}

/// Reads a stream to its end into `tail`.
pub(crate) async fn keep_last(stream: Option<impl AsyncRead + Unpin>, tail: Arc<Mutex<Tail>>) {
    let Some(mut stream) = stream else { return };
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut tail) = tail.lock() {
                    tail.push(&chunk[..n]);
                }
            }
        }
    }
}

pub(crate) fn failed(message: impl Into<String>) -> Outcome {
    Outcome::Failed { message: message.into() }
}

fn io_words(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => "no such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "permission denied".into(),
        _ => err.to_string(),
    }
}

#[async_trait]
impl Sandbox for HostSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            backend: "host".into(),
            isolated: false,
            network: NetworkAccess::Unrestricted,
            jobs: true,
            terminal: true,
            checkpoints: self.checkpoints.is_some(),
            lsp: true,
            services: true,
            toolkit: Vec::new(),
            actions: SandboxActionKind::ALL.into_iter().filter(|kind| !kind.needs_proxy()).collect(),
        }
    }

    async fn checkpoint(&self) -> Result<CheckpointId, SandboxError> {
        self.checkpoints()?.checkpoint().await
    }

    async fn restore(&self, checkpoint: &CheckpointId) -> Result<WorkspaceDiff, SandboxError> {
        self.checkpoints()?.restore(checkpoint).await
    }

    async fn diff(&self, from: &CheckpointId, to: Option<&CheckpointId>) -> Result<WorkspaceDiff, SandboxError> {
        self.checkpoints()?.diff(from, to).await
    }

    #[cfg(unix)]
    async fn open_terminal(&self, size: TerminalSize) -> Result<OpenTerminal, SandboxError> {
        let shell = crate::host_terminal::shell_or_default(self.shell.as_ref());
        crate::host_terminal::open(&self.terminal, &self.root, &shell, &self.hidden_env, size)
    }

    #[cfg(windows)]
    async fn open_terminal(&self, size: TerminalSize) -> Result<OpenTerminal, SandboxError> {
        crate::windows::terminal::open_host(&self.terminal, &self.root, self.shell.as_ref(), &self.hidden_env, size)
    }

    async fn start_service(&self, spec: ServiceSpec) -> Result<OpenService, SandboxError> {
        crate::host_service::open(&self.services, &self.root, &self.hidden_env, spec)
    }

    fn subscribe(&self) -> BoxStream<'static, SandboxEvent> {
        crate::events::stream(self.events.subscribe())
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        let outside = || Ok(Observation::failed(id.clone(), "path is outside the workspace"));
        let outcome = match action {
            SandboxAction::Exec { command, cwd, timeout_ms, background } => {
                let Some(dir) = self.resolve(cwd.as_deref().unwrap_or("")) else { return outside() };
                if background {
                    self.start_job(&command, &dir, timeout_ms)
                } else {
                    return self.exec(id, &command, &dir, timeout_ms).await;
                }
            }
            SandboxAction::JobStatus { job } => self.answer(&job, None),
            SandboxAction::JobOutput { job, tail_bytes } => self.answer(&job, Some(tail_bytes)),
            SandboxAction::JobStop { job } => self.stop_job(&job).await,
            SandboxAction::Intercepted | SandboxAction::Replay { .. } => {
                return Err(SandboxError::Unsupported("the host sandbox has no intercepting proxy".into()));
            }
            SandboxAction::ReadFile { path } => {
                let Some(path) = self.resolve(&path) else { return outside() };
                self.read(&path).await
            }
            SandboxAction::WriteFile { path: shown, content } => {
                let Some(path) = self.resolve(&shown) else { return outside() };
                match self.refused(&shown) {
                    Some(why) => failed(why),
                    None => self.write(&path, content).await,
                }
            }
            SandboxAction::Patch { path: shown, edits, expected_hash } => {
                let Some(path) = self.resolve(&shown) else { return outside() };
                match self.refused(&shown) {
                    Some(why) => failed(why),
                    None => self.patch(&path, &shown, &edits, &expected_hash).await,
                }
            }
            SandboxAction::ListDir { path } => {
                let Some(path) = self.resolve(&path) else { return outside() };
                self.list(&path).await
            }
            SandboxAction::RepoMap { budget, exclude } => {
                crate::repomap::run(&HostFiles(self), budget, &exclude, &self.repo_map).await
            }
            SandboxAction::Diagnostics { .. }
            | SandboxAction::Definition { .. }
            | SandboxAction::References { .. }
            | SandboxAction::Hover { .. } => {
                let (outcome, truncated) = self.lsp.run(&action, &HostFiles(self)).await;
                return Ok(Observation { truncated, ..Observation::new(id, outcome) });
            }
        };
        Ok(Observation::new(id, outcome))
    }

    /// File actions to protected paths fail; commands aren't stopped (This directory has no
    /// mounts, D-080).
    async fn protect(&self, rules: Vec<String>) -> Result<Protection, SandboxError> {
        let root = self.root.clone();
        let walked = rules.clone();
        let plan =
            tokio::task::spawn_blocking(move || crate::protect::plan(&root, &walked, ProtectionKind::FileActions))
                .await
                .map_err(|err| SandboxError::Other(format!("looking for protected paths failed: {err}")))?;
        let rules = crate::protect::Rules::new(rules);
        if let Some(checkpoints) = &self.checkpoints {
            checkpoints.set_protected(rules.clone());
        }
        *self.protected.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = rules;
        Ok(plan.protection)
    }

    async fn health(&self) -> Result<(), SandboxError> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(SandboxError::Unavailable(format!("{} is gone", self.root.display())))
        }
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        let stopped = self.jobs.lock().map(|jobs| jobs.stop_all()).unwrap_or_default();
        for job in stopped {
            job.wait().await;
        }
        term::end(&self.terminal, "the sandbox was reset").await;
        crate::host_service::end(&self.services, "the sandbox was reset").await;
        self.lsp.stop().await;
        // A running foreground command is killed when its future is dropped.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use breacher_contracts::conformance::sandbox::run;

    use super::*;

    /// A fresh, empty directory under the system temp dir.
    fn scratch() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "breacher-host-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn host(root: &Path) -> HostSandbox {
        let mut store = root.as_os_str().to_owned();
        store.push("-checkpoints");
        HostSandbox::new(HostConfig {
            root: root.to_path_buf(),
            hidden_env: Vec::new(),
            jobs: JobLimits::default(),
            shell: Some("/bin/sh".into()),
            checkpoints: Some(CheckpointConfig { dir: store.into(), cap: crate::checkpoint::DEFAULT_CAP }),
            lsp: LspConfig::default(),
        })
        .expect("host sandbox")
    }

    async fn run_action(sandbox: &HostSandbox, action: SandboxAction) -> Outcome {
        sandbox.execute(ActionId::new("t"), action).await.expect("execute").outcome
    }

    fn exec(command: &str) -> SandboxAction {
        SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: Some(10_000), background: false }
    }

    #[tokio::test]
    async fn host_sandbox_conforms() {
        run(|| host(&scratch())).await;
    }

    #[tokio::test]
    async fn a_repo_map_of_a_fixture_workspace_ranks_by_use_and_leaves_out_what_gitignore_says() {
        let root = scratch();
        for (path, text) in [
            (".gitignore", "generated/\n"),
            ("src/core.rs", "pub fn popular() {}\npub fn lonely() {}\n"),
            ("src/a.rs", "pub fn a() { popular(); }\n"),
            ("src/b.rs", "pub fn b() { popular(); }\n"),
            ("generated/g.rs", "pub fn made() { popular(); }\n"),
            ("target/t.rs", "pub fn built() {}\n"),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let outcome = run_action(&host(&root), SandboxAction::RepoMap { budget: 500, exclude: Vec::new() }).await;
        let Outcome::Text { content } = outcome else { panic!("a map is text, got {outcome:?}") };
        let at = |name: &str| content.find(name).unwrap_or_else(|| panic!("{name} is missing from:\n{content}"));
        assert!(at("src/core.rs") < at("src/a.rs"), "{content}");
        assert!(at("popular") < at("lonely") || !content.contains("lonely"), "{content}");
        assert!(!content.contains("generated/") && !content.contains("target/"), "{content}");
    }

    #[test]
    fn it_says_it_is_not_isolated() {
        let caps = host(&scratch()).capabilities();
        assert_eq!(caps.backend, "host");
        assert!(!caps.isolated);
    }

    #[test]
    fn a_missing_root_is_unavailable() {
        let missing = scratch().join("not-here");
        let config = HostConfig {
            root: missing,
            hidden_env: Vec::new(),
            jobs: JobLimits::default(),
            shell: None,
            checkpoints: None,
            lsp: LspConfig::default(),
        };
        let err = HostSandbox::new(config).unwrap_err();
        assert!(matches!(err, SandboxError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn writes_land_on_disk_with_their_folders() {
        let root = scratch();
        let sandbox = host(&root);
        let written = run_action(
            &sandbox,
            SandboxAction::WriteFile { path: "src/deep/new.txt".into(), content: "real\n".into() },
        )
        .await;
        assert_eq!(written, Outcome::Written { bytes: 5 });
        assert_eq!(std::fs::read_to_string(root.join("src").join("deep").join("new.txt")).unwrap(), "real\n");
    }

    #[tokio::test]
    async fn existing_files_are_read_and_listed() {
        let root = scratch();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        let sandbox = host(&root);
        assert_eq!(
            run_action(&sandbox, SandboxAction::ReadFile { path: "./a.txt".into() }).await,
            Outcome::File { content: "alpha".into(), hash: crate::patch::hash(b"alpha") }
        );
        let Outcome::Listing { entries } = run_action(&sandbox, SandboxAction::ListDir { path: ".".into() }).await
        else {
            panic!("expected a listing")
        };
        let names: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.is_dir, e.size)).collect();
        assert_eq!(names, vec![("a.txt", false, Some(5)), ("sub", true, None)]);
    }

    #[tokio::test]
    async fn binary_and_missing_files_fail_as_observations() {
        let root = scratch();
        std::fs::write(root.join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let sandbox = host(&root);
        let binary = run_action(&sandbox, SandboxAction::ReadFile { path: "blob.bin".into() }).await;
        assert_eq!(binary, failed("the file is not UTF-8 text"));
        let missing = run_action(&sandbox, SandboxAction::ReadFile { path: "nope.txt".into() }).await;
        assert_eq!(missing, failed("no such file or directory"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_out_of_the_root_is_refused() {
        let root = scratch();
        let outside = scratch();
        std::fs::write(outside.join("secret.txt"), "no").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let sandbox = host(&root);
        for action in [
            SandboxAction::ReadFile { path: "link/secret.txt".into() },
            SandboxAction::WriteFile { path: "link/new.txt".into(), content: "x".into() },
            SandboxAction::ListDir { path: "link".into() },
            SandboxAction::Exec { command: "ls".into(), cwd: Some("link".into()), timeout_ms: None, background: false },
        ] {
            let outcome = run_action(&sandbox, action).await;
            assert_eq!(outcome, failed("path is outside the workspace"));
        }
        assert!(!outside.join("new.txt").exists());
    }

    /// A link whose target doesn't exist: the write would create it, outside the root.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_that_leads_nowhere_is_never_written_through() {
        let root = scratch();
        let outside = scratch();
        std::os::unix::fs::symlink(outside.join("new.txt"), root.join("NOTES.md")).unwrap();
        std::os::unix::fs::symlink(outside.join("folder"), root.join("docs")).unwrap();
        let sandbox = host(&root);
        for path in ["NOTES.md", "docs/deep/new.txt"] {
            let outcome =
                run_action(&sandbox, SandboxAction::WriteFile { path: path.into(), content: "x".into() }).await;
            assert_eq!(outcome, failed("path is outside the workspace"), "{path}");
        }
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "something was made outside the root");
    }

    /// The same through a junction, which Windows lets any user make.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_junction_that_leads_nowhere_is_never_written_through() {
        let (root, outside) = (scratch(), scratch());
        let target = outside.join("gone");
        std::fs::create_dir(&target).unwrap();
        let sandbox = host(&root);
        let made = run_action(&sandbox, exec(&format!("mklink /j docs \"{}\"", target.display()))).await;
        assert!(matches!(made, Outcome::Exec { exit_code: Some(0), .. }), "{made:?}");
        std::fs::remove_dir(&target).unwrap();
        let write = SandboxAction::WriteFile { path: "docs/new.txt".into(), content: "x".into() };
        assert_eq!(run_action(&sandbox, write).await, failed("path is outside the workspace"));
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commands_run_in_the_root_or_the_given_folder() {
        let root = scratch();
        std::fs::create_dir(root.join("sub")).unwrap();
        let sandbox = host(&root);
        let Outcome::Exec { exit_code, stdout, .. } = run_action(&sandbox, exec("pwd -P")).await else {
            panic!("expected exec")
        };
        assert_eq!(exit_code, Some(0));
        assert_eq!(stdout.trim(), sandbox.root.display().to_string());
        let in_sub = SandboxAction::Exec {
            command: "touch made-here".into(),
            cwd: Some("sub".into()),
            timeout_ms: None,
            background: false,
        };
        run_action(&sandbox, in_sub).await;
        assert!(root.join("sub").join("made-here").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_codes_and_stderr_come_back() {
        let sandbox = host(&scratch());
        let outcome = run_action(&sandbox, exec("echo oops >&2; exit 3")).await;
        assert_eq!(outcome, Outcome::Exec { exit_code: Some(3), stdout: String::new(), stderr: "oops\n".into() });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hidden_variables_are_not_passed_on() {
        // HOME is set in any test run; the command must not see it once it is hidden (the
        // harness hides ANTHROPIC_API_KEY this way).
        let sandbox = HostSandbox::new(HostConfig {
            root: scratch(),
            hidden_env: vec!["HOME".into()],
            jobs: JobLimits::default(),
            shell: None,
            checkpoints: None,
            lsp: LspConfig::default(),
        })
        .expect("host sandbox");
        let Outcome::Exec { stdout, .. } = run_action(&sandbox, exec("echo \"[${HOME-unset}]\"")).await else {
            panic!("expected exec")
        };
        assert_eq!(stdout.trim(), "[unset]");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_past_its_limit_times_out() {
        let sandbox = host(&scratch());
        let slow =
            SandboxAction::Exec { command: "sleep 5".into(), cwd: None, timeout_ms: Some(100), background: false };
        let err = sandbox.execute(ActionId::new("t"), slow).await.unwrap_err();
        assert_eq!(err, SandboxError::Timeout);
    }

    /// Whether the process whose id is in `file` is gone (a zombie counts) within two seconds.
    #[cfg(unix)]
    async fn gone(file: &Path) -> bool {
        let pid: i32 = std::fs::read_to_string(file).unwrap().trim().parse().unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        for _ in 0..100 {
            let zombie = std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()))
                .is_ok_and(|stat| stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')));
            if zombie || rustix::process::test_kill_process(pid).is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// Whether it times out, is interrupted or finishes, a command leaves nothing running.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_ends_with_what_it_started() {
        let root = scratch();
        let sandbox = host(&root);
        let started = |file: &str, then: &str| SandboxAction::Exec {
            command: format!("sleep 4244 >/dev/null 2>&1 & echo $! > {file}; {then}"),
            cwd: None,
            timeout_ms: Some(1000),
            background: false,
        };
        let id = || ActionId::new("t");
        assert_eq!(sandbox.execute(id(), started("limit", "wait")).await.unwrap_err(), SandboxError::Timeout);
        assert!(gone(&root.join("limit")).await, "a child outlived the time limit");

        let interrupted = sandbox.execute(id(), started("interrupt", "wait"));
        assert!(tokio::time::timeout(Duration::from_millis(500), interrupted).await.is_err());
        assert!(gone(&root.join("interrupt")).await, "a child outlived the interrupt");

        sandbox.execute(id(), started("done", "true")).await.expect("execute");
        assert!(gone(&root.join("done")).await, "a child outlived its command");

        // A child that holds the output doesn't keep the command waiting for it.
        let before = Instant::now();
        assert_eq!(stdout_of(&sandbox, "sleep 4245 & echo quick").await, "quick\n");
        assert!(before.elapsed() < Duration::from_secs(5), "the command waited for its child");
    }

    #[cfg(unix)]
    fn background(command: &str) -> SandboxAction {
        SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: true }
    }

    #[cfg(unix)]
    async fn stdout_of(sandbox: &HostSandbox, command: &str) -> String {
        let Outcome::Exec { stdout, .. } = run_action(sandbox, exec(command)).await else { panic!("expected exec") };
        stdout
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_a_job_kills_its_process_group() {
        let root = scratch();
        let sandbox = host(&root);
        let Outcome::Started { job } = run_action(&sandbox, background("sleep 4242 & echo $! > child.pid; wait")).await
        else {
            panic!("expected Started")
        };
        for _ in 0..250 {
            if std::fs::read_to_string(root.join("child.pid")).is_ok_and(|pid| pid.ends_with('\n')) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let alive = "kill -0 $(cat child.pid) 2>/dev/null && echo alive || echo dead";
        assert_eq!(stdout_of(&sandbox, alive).await, "alive\n");
        let Outcome::Text { content } = run_action(&sandbox, SandboxAction::JobStop { job }).await else {
            panic!("expected text")
        };
        assert!(content.contains("was stopped"), "{content}");
        // A killed child may linger as a zombie for a moment before it is reaped.
        let mut state = String::new();
        for _ in 0..100 {
            state = stdout_of(&sandbox, alive).await;
            if state == "dead\n" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state, "dead\n", "the job's child survived its stop");
    }

    /// What quitting does: the sandbox is dropped inside the runtime, then the runtime is
    /// dropped, so the job's task never runs again.
    #[cfg(unix)]
    #[test]
    fn jobs_end_when_the_app_quits() {
        let root = scratch();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        runtime.block_on(async {
            let sandbox = host(&root);
            let start = background("sleep 4243 & echo $! > child.pid; wait");
            assert!(matches!(run_action(&sandbox, start).await, Outcome::Started { .. }));
            for _ in 0..250 {
                if std::fs::read_to_string(root.join("child.pid")).is_ok_and(|pid| pid.ends_with('\n')) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            drop(sandbox);
        });
        drop(runtime);
        let pid: i32 = std::fs::read_to_string(root.join("child.pid")).unwrap().trim().parse().unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        // A killed child may linger as a zombie until its new parent reaps it.
        let gone = (0..100).any(|_| {
            let alive = rustix::process::test_kill_process(pid).is_ok()
                && !std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero())).is_ok_and(|stat| {
                    stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
                });
            if alive {
                std::thread::sleep(Duration::from_millis(20));
            }
            !alive
        });
        assert!(gone, "the job's child {} outlived the session", pid.as_raw_nonzero());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn jobs_do_not_see_hidden_variables() {
        let sandbox = HostSandbox::new(HostConfig {
            root: scratch(),
            hidden_env: vec!["HOME".into()],
            jobs: JobLimits::default(),
            shell: None,
            checkpoints: None,
            lsp: LspConfig::default(),
        })
        .expect("host sandbox");
        let mut events = sandbox.subscribe();
        let Outcome::Started { job } = run_action(&sandbox, background("echo \"[${HOME-unset}]\"")).await else {
            panic!("expected Started")
        };
        let event = tokio::time::timeout(Duration::from_secs(10), futures::StreamExt::next(&mut events)).await;
        assert!(matches!(event, Ok(Some(SandboxEvent::JobFinished { exit_code: Some(0), .. }))), "{event:?}");
        let Outcome::Text { content } = run_action(&sandbox, SandboxAction::JobOutput { job, tail_bytes: 100 }).await
        else {
            panic!("expected text")
        };
        assert!(content.contains("[unset]"), "{content}");
    }

    /// Reads a terminal's events until its output contains `want` (10 s at most).
    #[cfg(any(unix, windows))]
    async fn shown(open: &mut breacher_contracts::OpenTerminal, want: &str) -> String {
        use futures::StreamExt;
        let mut seen = String::new();
        let wait = async {
            while !seen.contains(want) {
                match open.events.next().await {
                    Some(breacher_contracts::TerminalEvent::Output(bytes)) => {
                        seen.push_str(&String::from_utf8_lossy(&bytes))
                    }
                    other => panic!("the terminal ended before {want:?}: {other:?} after {seen:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.unwrap_or_else(|_| panic!("no {want:?}"));
        seen
    }

    const SIZE: TerminalSize = TerminalSize { cols: 80, rows: 24 };

    #[cfg(unix)]
    #[tokio::test]
    async fn the_terminal_hides_the_secret_variables_and_starts_in_the_root() {
        let root = scratch();
        let sandbox = HostSandbox::new(HostConfig {
            root: root.clone(),
            hidden_env: vec!["HOME".into()],
            jobs: JobLimits::default(),
            shell: Some("/bin/sh".into()),
            checkpoints: None,
            lsp: LspConfig::default(),
        })
        .expect("host sandbox");
        let mut open = sandbox.open_terminal(SIZE).await.expect("open");
        open.terminal
            .write(b"echo \"[${HOME-unset}]-$((1+1))\" > seen.txt; pwd -P >> seen.txt; echo done-$((2+2))\r")
            .await
            .unwrap();
        shown(&mut open, "done-4").await;
        let seen = std::fs::read_to_string(root.join("seen.txt")).unwrap();
        assert_eq!(seen, format!("[unset]-2\n{}\n", sandbox.root.display()));
    }

    /// What quitting does: the sandbox is dropped inside the runtime, then the runtime. The
    /// terminal's handle is leaked here, so only the sandbox can end it.
    #[cfg(unix)]
    #[test]
    fn the_terminal_ends_when_the_app_quits() {
        let root = scratch();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        runtime.block_on(async {
            let sandbox = host(&root);
            let mut open = sandbox.open_terminal(SIZE).await.expect("open");
            open.terminal.write(b"echo $$ > shell.pid; echo ready-$((3+3))\r").await.unwrap();
            shown(&mut open, "ready-6").await;
            std::mem::forget(open);
            drop(sandbox);
        });
        drop(runtime);
        let pid: i32 = std::fs::read_to_string(root.join("shell.pid")).unwrap().trim().parse().unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        let gone = (0..100).any(|_| {
            let alive = rustix::process::test_kill_process(pid).is_ok()
                && !std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero())).is_ok_and(|stat| {
                    stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
                });
            if alive {
                std::thread::sleep(Duration::from_millis(20));
            }
            !alive
        });
        assert!(gone, "the terminal's shell {} outlived the session", pid.as_raw_nonzero());
    }

    /// The Windows terminal (D-183): the user's shell (here `cmd`) on a pseudo console, in the
    /// root, without the hidden variables.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_windows_terminal_hides_the_secret_variables_and_starts_in_the_root() {
        let root = scratch();
        let comspec = PathBuf::from(std::env::var_os("ComSpec").expect("ComSpec"));
        let sandbox = HostSandbox::new(HostConfig {
            root: root.clone(),
            hidden_env: vec!["PROCESSOR_REVISION".into()],
            jobs: JobLimits::default(),
            shell: Some(comspec),
            checkpoints: None,
            lsp: LspConfig::default(),
        })
        .expect("host sandbox");
        let mut open = sandbox.open_terminal(SIZE).await.expect("open");
        open.terminal
            .write(b"echo [%PROCESSOR_REVISION%]> seen.txt& cd >> seen.txt& echo done-%COMPUTERNAME:~0,0%4\r")
            .await
            .unwrap();
        shown(&mut open, "done-4").await;
        let seen = std::fs::read_to_string(root.join("seen.txt")).unwrap();
        let root = crate::winplan::plain_dir(&sandbox.root);
        assert_eq!(seen, format!("[%PROCESSOR_REVISION%]\r\n{}\r\n", root.display()));
    }

    /// Quitting ends the terminal's shell and what it started, even with its handle leaked.
    #[cfg(windows)]
    #[test]
    fn the_windows_terminal_ends_when_the_app_quits() {
        let root = scratch();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let tick = root.join("tick.txt");
        runtime.block_on(async {
            let sandbox = HostSandbox::new(HostConfig {
                root: root.clone(),
                hidden_env: Vec::new(),
                jobs: JobLimits::default(),
                shell: std::env::var_os("ComSpec").map(PathBuf::from),
                checkpoints: None,
                lsp: LspConfig::default(),
            })
            .expect("host sandbox");
            let mut open = sandbox.open_terminal(SIZE).await.expect("open");
            // A child that appends to a file for ever, started in the background.
            open.terminal.write(b"start /b cmd /d /c \"for /l %i in (0,0,1) do @echo x>> tick.txt\" & echo ready-%COMPUTERNAME:~0,0%6\r").await.unwrap();
            shown(&mut open, "ready-6").await;
            std::mem::forget(open);
            drop(sandbox);
        });
        drop(runtime);
        std::thread::sleep(Duration::from_millis(500));
        let len = || std::fs::metadata(&tick).map(|m| m.len()).unwrap_or(0);
        let before = len();
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(len(), before, "a process the terminal started outlived the session");
    }

    /// A foreground command's background child dies with it, so it can't keep the command
    /// waiting on its output until the time limit (D-182).
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_command_ends_with_its_tree() {
        let root = scratch();
        let sandbox = host(&root);
        let started = Instant::now();
        let action = SandboxAction::Exec {
            command: "start /b ping -n 30 127.0.0.1 & echo quick".into(),
            cwd: None,
            timeout_ms: Some(20_000),
            background: false,
        };
        let observation = sandbox.execute(ActionId::new("t"), action).await.expect("execute");
        let Outcome::Exec { stdout, .. } = observation.outcome else { panic!("expected exec") };
        assert!(stdout.contains("quick"), "{stdout}");
        assert!(started.elapsed() < Duration::from_secs(10), "the command waited for its child");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_command_past_its_limit_answers_with_what_it_had_printed() {
        let sandbox = host(&scratch());
        let slow = SandboxAction::Exec {
            command: "echo building& ping -n 30 127.0.0.1 >nul".into(),
            cwd: None,
            timeout_ms: Some(1500),
            background: false,
        };
        let observation = sandbox.execute(ActionId::new("t"), slow).await.expect("an answer");
        let Outcome::Exec { exit_code, stdout, .. } = &observation.outcome else { panic!("{observation:?}") };
        assert_eq!((*exit_code, stdout.trim()), (None, "building"));
        assert!(observation.warnings.iter().any(|w| w.contains("time limit")), "{observation:?}");
    }

    /// `cmd` runs only the first line of its command and says nothing of the rest.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_command_of_several_lines_is_refused_not_run_in_part() {
        let root = scratch();
        let sandbox = host(&root);
        for background in [false, true] {
            let action = SandboxAction::Exec {
                command: "echo one> one.txt\necho two> two.txt".into(),
                cwd: None,
                timeout_ms: None,
                background,
            };
            let outcome = run_action(&sandbox, action).await;
            assert!(matches!(&outcome, Outcome::Failed { message } if message.contains("one line")), "{outcome:?}");
        }
        assert!(!root.join("one.txt").exists(), "the first line ran");
        let Outcome::Exec { stdout, .. } = run_action(&sandbox, exec("echo one\r\n")).await else {
            panic!("expected exec")
        };
        assert_eq!(stdout.trim(), "one", "a line break at the end is nothing");
    }

    /// Without `/s` and a pair of quotes of its own, `cmd` takes the command's first and last.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_command_keeps_its_quotes_and_starts_in_the_root() {
        let root = scratch();
        std::fs::create_dir(root.join("two words")).unwrap();
        std::fs::write(root.join("two words").join("say.cmd"), "@echo [%~1]\r\n").unwrap();
        std::fs::write(root.join("caf\u{e9}.txt"), "x").unwrap();
        let sandbox = host(&root);
        let quoted = run_action(&sandbox, exec("\"two words\\say.cmd\" \"a b\"")).await;
        assert!(matches!(&quoted, Outcome::Exec { stdout, .. } if stdout.trim() == "[a b]"), "{quoted:?}");
        // `dir` writes in the console's code page. One without the letter writes another.
        let listed = run_action(&sandbox, exec("dir /b *.txt")).await;
        assert!(
            matches!(&listed, Outcome::Exec { stdout, .. } if stdout.starts_with("caf") && !stdout.contains('\u{fffd}')),
            "{listed:?}"
        );
    }

    /// A service that is a batch file, in a folder with a space (as Node's `npx.cmd` is).
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_service_that_is_a_batch_file_gets_its_arguments() {
        use futures::StreamExt;
        let folder = scratch().join("two words");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("serve.cmd"), "@echo [%~1]\r\n").unwrap();
        let sandbox = host(&scratch());
        let program = folder.join("serve.cmd").display().to_string();
        let spec = ServiceSpec { program, args: vec!["a b".into()], env: Vec::new() };
        let mut open = sandbox.start_service(spec).await.expect("it starts");
        let first = tokio::time::timeout(Duration::from_secs(10), open.events.next()).await.expect("an event");
        let Some(breacher_contracts::ServiceEvent::Output(said)) = first else { panic!("{first:?}") };
        assert_eq!(String::from_utf8_lossy(&said).trim(), "[a b]");
    }

    /// A language server npm installed: `<name>.cmd`, beside a shell script called `<name>`.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_language_server_that_is_a_batch_file_starts() {
        let root = scratch();
        std::fs::write(root.join("fake-ls"), "#!/bin/sh\n").unwrap();
        std::fs::write(root.join("fake-ls.cmd"), "@echo ready %1\r\n").unwrap();
        let spawner = HostSpawn { root: root.clone(), hidden_env: Vec::new() };
        let program = root.join("fake-ls").display().to_string();
        assert!(spawner.installed(&program));
        let mut server = spawner.spawn(&[program, "--stdio".into()]).await.expect("it starts");
        let mut said = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut server.reader, &mut said).await.unwrap();
        assert_eq!(said.trim(), "ready --stdio");
        assert!(!spawner.installed("breacher-no-such-language-server"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn long_output_is_cut() {
        let sandbox = host(&scratch());
        let Outcome::Exec { stdout, .. } = run_action(&sandbox, exec("yes 'abcd efgh' | head -c 100000")).await else {
            panic!("expected exec")
        };
        let (kept, note) = stdout.split_once("\n… [").expect("a note on what was cut");
        assert!(kept.starts_with("abcd efgh\nabcd efgh\n"));
        // The cap falls inside a line: the cut moves back to the line break (D-074).
        assert_eq!(kept.len(), crate::foreground::OUTPUT_CAP / 10 * 10);
        assert!(kept.ends_with("abcd efgh\n"), "{}", &kept[kept.len() - 20..]);
        assert_eq!(note, format!("{} more bytes not shown]", 100_000 - kept.len()));
    }
}
