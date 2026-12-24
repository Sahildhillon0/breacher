//! The Windows sandbox (D-172 to D-174): commands run in an AppContainer, each in a Job Object
//! of its own. Its pure parts (`winplan.rs`) are tested everywhere; the conformance suite and
//! isolation tests (`tests/windows_conformance.rs`) pass on the `windows-latest` CI runner and
//! on a Windows 11 machine, where it was also checked by hand (commands, the terminal, jobs,
//! pastes and background sessions).
//!
//! What each command gets: an AppContainer token with **no capabilities** (so no network,
//! loopback included, and none of the user's libraries, documents or devices), full access to
//! the workspace through one inherited ACL entry for the container's SID, its own `TEMP`, only
//! the system's and the user-folder environment variables (`winplan::command_env`, never the
//! harness's others), and a
//! Job Object that kills everything in it when the command ends (its leftovers get 250 ms to finish
//! their output, as in This directory), is stopped, times out, or the sandbox goes away, with the Linux sandbox's limits (512 processes, 4 GiB per process, CPU
//! time up to the time limit) and every UI restriction.
//!
//! What it does **not** stop, unlike the Linux sandbox:
//! * reading what AppContainers may read by default: most of `C:\Windows` and `C:\Program
//!   Files`, and anything else whose ACL grants `ALL APPLICATION PACKAGES`;
//! * kernel or Win32k attacks on the OS itself (there is no seccomp; Win32k isn't locked down);
//! * changes to protected paths by commands: only file actions are refused (D-080's
//!   `FileActions`); there is no read-only mount, and a deny entry wouldn't stop a delete through
//!   the parent folder, so none is set;
//! * a network allowlist: there is no proxy here, so the network is simply not granted, and the
//!   capabilities report it as `Unrestricted` because nothing here has proved it is off (D-173).
//!   Read it together with `isolated`: it doesn't mean commands have the host's network.
//!
//! File actions, undo and the repo map are done by the harness on the host, inside the
//! workspace, by the same code as This directory (`HostSandbox`), with Windows' path tricks
//! (`..`, drives, UNC, streams, device and 8.3 names) refused first. Language servers and
//! services are not offered: they would run outside the container.
//!
//! The `ctrl+t` terminal (D-183) is `cmd.exe` in the container, on a pseudo console, with the
//! commands' environment and limits but no CPU time limit, in a Job Object of its own that
//! ends everything in it when the terminal closes. The console host that draws its screen is
//! this process's child, outside the container: what the shell writes reaches it only as
//! console traffic, as it would reach any console window.
//!
//! The workspace's ACL entry is taken off and the profile deleted when the last sandbox on it in
//! this process is dropped (two tabs share one); a run that is killed leaves both behind until
//! the next run on the same folder, which reuses the profile. Two Breacher processes on one folder
//! still cut each other off when the first quits. Adding the entry walks the whole tree, so a
//! large workspace starts slowly.

// The only `unsafe` in the workspace (D-174): Win32 has no safe AppContainer or Job Object API.
#[allow(unsafe_code)]
mod container;
// The Job Object every This-directory command runs in (D-182): Win32 too.
#[allow(unsafe_code)]
pub(crate) mod tree;
// Reading the console's code page: Win32 again.
#[allow(unsafe_code)]
pub(crate) mod oem;
// The pseudo console the `ctrl+t` terminal runs on (D-183): Win32 too.
#[allow(unsafe_code)]
pub(crate) mod pty;
pub(crate) mod terminal;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio::sync::broadcast;

use breacher_contracts::{
    ActionId, CheckpointId, JobId, NetworkAccess, Observation, OpenTerminal, Outcome, Protection, Sandbox,
    SandboxAction, SandboxActionKind, SandboxCapabilities, SandboxError, SandboxEvent, TerminalSize, WorkspaceDiff,
};

use crate::JobLimits;
use crate::checkpoint::CheckpointConfig;
use crate::host::{DEFAULT_TIMEOUT, DRAIN, HostConfig, HostSandbox, LINGER, MAX_TIMEOUT, failed, keep_last};
use crate::job::{End, Handles, Job, Table, no_such_job};
use crate::lsp::LspConfig;
use crate::winplan;
use container::Container;

/// What the status line shows.
pub const BACKEND: &str = "appcontainer";

/// The actions it offers: everything but the language servers.
const ACTIONS: [SandboxActionKind; 9] = [
    SandboxActionKind::Exec,
    SandboxActionKind::ReadFile,
    SandboxActionKind::WriteFile,
    SandboxActionKind::Patch,
    SandboxActionKind::ListDir,
    SandboxActionKind::JobStatus,
    SandboxActionKind::JobOutput,
    SandboxActionKind::JobStop,
    SandboxActionKind::RepoMap,
];

/// Settings for [`WindowsSandbox`]. The harness fills them in; this module reads no config.
#[derive(Debug, Clone)]
pub struct WindowsConfig {
    /// The workspace. Every path is relative to it.
    pub root: PathBuf,
    /// Environment variables commands must not see (matched ignoring case).
    pub hidden_env: Vec<String>,
    /// Limits on background jobs.
    pub jobs: JobLimits,
    /// Where checkpoints (undo) are kept; `None` for none.
    pub checkpoints: Option<CheckpointConfig>,
}

/// Commands in an AppContainer and a Job Object; files through [`HostSandbox`].
pub struct WindowsSandbox {
    files: HostSandbox,
    container: Arc<Container>,
    /// The workspace, canonical: where the terminal opens.
    root: PathBuf,
    /// The open terminal, if any.
    terminal: terminal::Slot,
    hidden_env: Vec<String>,
    job_limits: JobLimits,
    jobs: Mutex<Table>,
    events: broadcast::Sender<SandboxEvent>,
}

impl std::fmt::Debug for WindowsSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsSandbox").field("files", &self.files).finish_non_exhaustive()
    }
}

impl Drop for WindowsSandbox {
    /// Its jobs end with it; a job whose task never runs again still ends when its Job Object's
    /// handle is closed.
    fn drop(&mut self) {
        if let Ok(jobs) = self.jobs.lock() {
            jobs.stop_all();
        }
        terminal::end_now(&self.terminal);
    }
}

impl WindowsSandbox {
    /// A sandbox on `config.root`, which must be an existing directory. Fails `Unavailable` when
    /// the AppContainer can't be set up; never falls back to running commands unconfined.
    pub fn new(config: WindowsConfig) -> Result<Self, SandboxError> {
        let files = HostSandbox::new(HostConfig {
            root: config.root.clone(),
            hidden_env: config.hidden_env.clone(),
            jobs: config.jobs,
            shell: None,
            checkpoints: config.checkpoints,
            lsp: LspConfig::default(),
        })?;
        let root = config.root.canonicalize().map_err(|err| SandboxError::Unavailable(err.to_string()))?;
        let container = Container::new(&root)
            .map_err(|err| SandboxError::Unavailable(format!("the Windows sandbox can't start: {err}")))?;
        Ok(Self {
            files,
            container: Arc::new(container),
            root,
            terminal: terminal::Slot::default(),
            hidden_env: config.hidden_env,
            job_limits: config.jobs,
            jobs: Mutex::new(Table::new(config.jobs.max_running as usize, config.jobs.output_cap as usize, "")),
            events: broadcast::channel(crate::events::CAPACITY).0,
        })
    }

    /// The environment every command gets.
    fn env(&self) -> Vec<(String, String)> {
        let vars = std::env::vars_os()
            .filter_map(|(name, value)| match (name.into_string(), value.into_string()) {
                (Ok(name), Ok(value)) => Some((name, value)),
                (name, _) => {
                    tracing::warn!("an environment variable that isn't Unicode is not passed to commands: {name:?}");
                    None
                }
            })
            .collect();
        winplan::command_env(vars, &self.hidden_env, &self.container.temp().to_string_lossy())
    }

    async fn exec(
        &self,
        id: ActionId,
        command: &str,
        cwd: &Path,
        timeout_ms: Option<u64>,
    ) -> Result<Observation, SandboxError> {
        let limit = timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis).min(MAX_TIMEOUT);
        // An interrupt drops `child`, closing its job and killing everything in it.
        let mut child = match self.container.spawn(command, cwd, &self.env(), limit) {
            Ok(child) => child,
            Err(err) => return Ok(Observation::failed(id, format!("couldn't start the command: {err}"))),
        };
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(SandboxError::Other("the command's output wasn't captured".into()));
        };
        crate::foreground::attend(id, limit, (stdout, stderr), child.wait(), || child.kill()).await
    }

    fn start_job(&self, command: &str, cwd: &Path, timeout_ms: Option<u64>) -> Outcome {
        let (job, handles) =
            match self.jobs.lock().map_err(|_| "jobs unavailable".to_string()).and_then(|mut t| t.add()) {
                Ok(added) => added,
                Err(message) => return Outcome::Failed { message },
            };
        let limits = &self.job_limits;
        let limit = timeout_ms.map_or(limits.default_timeout, Duration::from_millis).min(limits.max_timeout);
        let id = job.id.clone();
        let events = self.events.clone();
        let spawned = self.container.spawn(command, cwd, &self.env(), limit);
        tokio::spawn(async move {
            let event = run_job(job, handles, spawned, limit).await;
            let _ = events.send(event);
        });
        Outcome::Started { job: id }
    }

    fn answer(&self, id: &JobId, tail_bytes: Option<u64>) -> Outcome {
        match self.jobs.lock() {
            Ok(jobs) => jobs.answer(id, tail_bytes),
            Err(_) => failed("jobs unavailable"),
        }
    }

    async fn stop_job(&self, id: &JobId) -> Outcome {
        let Some(job) = self.jobs.lock().ok().and_then(|jobs| jobs.find(id)) else { return no_such_job(id) };
        job.stop();
        job.wait().await;
        Outcome::Text { content: job.status() }
    }
}

/// Runs a background job to its end, as the host backend does, but the whole job is killed
/// through its Job Object.
async fn run_job(
    job: Arc<Job>,
    handles: Handles,
    spawned: std::io::Result<container::Confined>,
    limit: Duration,
) -> SandboxEvent {
    let started = Instant::now();
    let Handles { mut stop, done } = handles;
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => {
            return job.finish(done, End::Failed(format!("couldn't start the command: {err}")), started.elapsed());
        }
    };
    let out = tokio::spawn(keep_last(child.stdout.take(), Arc::clone(&job.stdout)));
    let err = tokio::spawn(keep_last(child.stderr.take(), Arc::clone(&job.stderr)));
    let aborts = [out.abort_handle(), err.abort_handle()];
    let collect = async {
        let _ = (out.await, err.await);
    };
    tokio::pin!(collect);
    let end = tokio::select! {
        status = child.wait() => End::Exited(status.ok().flatten()),
        _ = tokio::time::sleep(limit) => End::TimedOut,
        _ = &mut stop => End::Stopped,
    };
    let mut drained = false;
    if matches!(end, End::Exited(_)) {
        drained = tokio::time::timeout(LINGER, &mut collect).await.is_ok();
    }
    child.kill();
    if !drained && tokio::time::timeout(DRAIN, &mut collect).await.is_err() {
        aborts.iter().for_each(|task| task.abort());
    }
    job.finish(done, end, started.elapsed())
}

#[async_trait]
impl Sandbox for WindowsSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        let files = self.files.capabilities();
        SandboxCapabilities {
            backend: BACKEND.into(),
            isolated: true,
            network: NetworkAccess::Unrestricted,
            jobs: true,
            terminal: true,
            checkpoints: files.checkpoints,
            lsp: false,
            services: false,
            toolkit: Vec::new(),
            actions: ACTIONS.to_vec(),
        }
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        let kind = action.kind();
        if !ACTIONS.contains(&kind) {
            return Err(SandboxError::Unsupported(format!(
                "{kind:?} isn't available in the Windows sandbox: language servers would run outside the AppContainer"
            )));
        }
        let outcome = match action {
            SandboxAction::Exec { command, cwd, timeout_ms, background } => {
                let dir = match winplan::check_path(cwd.as_deref().unwrap_or("")) {
                    Ok(dir) => self.files.resolve(&dir),
                    Err(why) => return Ok(Observation::failed(id, why)),
                };
                let Some(dir) = dir.filter(|dir| dir.is_dir()) else {
                    return Ok(Observation::failed(id, "the working directory isn't in the workspace"));
                };
                // Before a job takes its place among the running ones.
                if let Err(why) = winplan::shell_args(&command) {
                    return Ok(Observation::failed(id, why));
                }
                if background {
                    self.start_job(&command, &dir, timeout_ms)
                } else {
                    return self.exec(id, &command, &dir, timeout_ms).await;
                }
            }
            SandboxAction::JobStatus { job } => self.answer(&job, None),
            SandboxAction::JobOutput { job, tail_bytes } => self.answer(&job, Some(tail_bytes)),
            SandboxAction::JobStop { job } => self.stop_job(&job).await,
            SandboxAction::ReadFile { ref path }
            | SandboxAction::WriteFile { ref path, .. }
            | SandboxAction::Patch { ref path, .. }
            | SandboxAction::ListDir { ref path } => match winplan::check_path(path) {
                Ok(_) => return self.files.execute(id, action).await,
                Err(why) => failed(why),
            },
            other => return self.files.execute(id, other).await,
        };
        Ok(Observation::new(id, outcome))
    }

    async fn health(&self) -> Result<(), SandboxError> {
        self.files.health().await
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        let stopped = self.jobs.lock().map(|jobs| jobs.stop_all()).unwrap_or_default();
        for job in stopped {
            job.wait().await;
        }
        terminal::end(&self.terminal, "the sandbox was reset").await;
        self.files.reset().await
    }

    async fn checkpoint(&self) -> Result<CheckpointId, SandboxError> {
        self.files.checkpoint().await
    }

    async fn restore(&self, checkpoint: &CheckpointId) -> Result<WorkspaceDiff, SandboxError> {
        self.files.restore(checkpoint).await
    }

    async fn diff(&self, from: &CheckpointId, to: Option<&CheckpointId>) -> Result<WorkspaceDiff, SandboxError> {
        self.files.diff(from, to).await
    }

    async fn open_terminal(&self, size: TerminalSize) -> Result<OpenTerminal, SandboxError> {
        let mut env = self.env();
        // Says where the shell is, as the Linux sandbox's `PS1` does.
        env.push(("PROMPT".into(), "sandbox $P$G".into()));
        let (container, root) = (Arc::clone(&self.container), self.root.clone());
        terminal::open(&self.terminal, size, move |size| container.spawn_terminal(&root, &env, size))
    }

    /// File actions to protected paths fail; commands aren't stopped (see the module docs).
    async fn protect(&self, rules: Vec<String>) -> Result<Protection, SandboxError> {
        self.files.protect(rules).await
    }

    fn subscribe(&self) -> BoxStream<'static, SandboxEvent> {
        crate::events::stream(self.events.subscribe())
    }
}
