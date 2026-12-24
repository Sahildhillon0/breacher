//! The Linux backend: `breacher-sandboxd`, run out of process inside bubblewrap.
//!
//! The same client starts the daemon in a podman or docker container ([`crate::container`]),
//! which is how it runs on macOS and Windows too (D-178): only the client is built there, it
//! speaks to the Linux daemon over the engine's stdin and stdout, and the network stays off
//! because the allowlist proxy is Linux-only (D-180).
//!
//! [`BwrapSandbox`] starts the daemon on first use and talks to it over the framed protocol in
//! [`crate::protocol`]. The daemon runs in fresh user, PID, network, IPC, UTS and cgroup
//! namespaces with every capability dropped, a clean environment, a read-only `/usr`, a private
//! `/tmp`, `/proc` and `/dev`, and the workspace bound read-write at `/workspace`. Nothing else
//! of the host is mounted: no home directory, `/run/user`, D-Bus, keyring, X11 or Wayland
//! sockets, `/sys` or host `/tmp`.
//!
//! Paths the project policy protects (#5, D-080) are bound read-only over themselves inside
//! the workspace, and each directory above one is bound over itself too: a mount point can't be
//! renamed or removed, so neither the path nor a parent of it can be moved away. New rules
//! restart the daemon, since mounts are fixed when it starts.
//!
//! When the user's systemd instance can create scopes (cgroup v2 delegation), the whole sandbox
//! runs in a transient scope (`systemd-run --user --scope`) with `MemoryMax`, `MemorySwapMax=0`
//! and `TasksMax`. Otherwise only the per-process rlimits apply, and the backend name says so.
//! It says so too when `bwrap` is too old for `--disable-userns`. `bwrap` is tried before a
//! sandbox is offered: a system may have it and still refuse it the namespaces.
//!
//! Requests carry ids and may overlap: a writer task sends whole frames, and a reader task
//! routes each reply to its caller and each event to [`Sandbox::subscribe`]rs. The connection
//! lock is held only to start a daemon, so `reset`, the job actions and `subscribe` work while
//! a command runs. Foreground `Exec`s still run one at a time (a second one waits its turn).
//! Dropping an `execute` future cancels its command: the dropped call queues a `Cancel` for the
//! daemon, which kills the command and still answers. If the daemon dies, waiting calls fail
//! with [`SandboxError::Unavailable`], every job it was running is reported as finished, and the
//! next call starts a new daemon.
//!
//! Background jobs run in the daemon under the same isolation as foreground commands; see
//! `breacher-sandboxd`'s `jobs.rs` for how each job's process tree is tracked and ended.
//!
//! The user's terminal (D-066) is a PTY job in the daemon. Its output arrives as frames routed
//! to its own stream (never the shared event broadcast, where a flood would make other
//! subscribers skip events); each chunk is acknowledged as the stream yields it, and the daemon
//! sends at most a window of unacknowledged output, so a slow reader makes the shell wait
//! instead of losing output or growing memory.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

use breacher_contracts::{
    ActionId, CheckpointId, HttpExchange, JobId, NetRequest, NetworkAccess, NetworkPolicy, Observation, OpenService,
    OpenTerminal, Outcome, Protection, ProtectionKind, ReplayRequest, Sandbox, SandboxAction, SandboxActionKind,
    SandboxCapabilities, SandboxError, SandboxEvent, Service, ServiceEvent, ServiceSpec, Terminal, TerminalEvent,
    TerminalSize, TubeInfo, TubeTarget, WorkspaceDiff,
};

use crate::JobLimits;
use crate::protocol::{FromDaemon, Limits, Op, Reply, Rlimits, ToDaemon, VERSION, encode, read_frame, write_frame};
use crate::proxy::Proxy;

/// Where the network proxy's directory is mounted inside the sandbox.
const PROXY_INSIDE: &str = "/run/breacher";
/// The file name of the intercepting proxy's CA certificate (public) in the proxy's directory. The
/// CA private key stays on the host and is never written here (Stage 19, #22).
const CA_FILE: &str = "breacher-ca.pem";
/// The home of the user's terminal inside the sandbox; agent commands can't reach it.
const TERMINAL_HOME: &str = "/breacher-home";
/// Where the daemon binary is mounted inside the sandbox.
const DAEMON_INSIDE: &str = "/.breacher/breacher-sandboxd";
/// The few `/etc` entries commands need (user names, the dynamic linker cache, the time zone,
/// Debian-style `alternatives` symlinks). Bound read-only if they exist.
const ETC: [&str; 10] = [
    "passwd",
    "group",
    "nsswitch.conf",
    "ld.so.cache",
    "ld.so.conf",
    "localtime",
    "alternatives",
    // The public CA trust store, so TLS through the network proxy can verify servers.
    "ssl",
    "ca-certificates",
    "pki",
];
/// How long the daemon gets to start and answer the handshake.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// Extra time the client allows past a command's own limit before giving up on the daemon.
const GRACE: Duration = Duration::from_secs(15);
/// How long a non-`Exec` request may take.
const QUICK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a repo map may take. It reads much of the workspace, which takes a while on a slow
/// mount.
const MAP_TIMEOUT: Duration = Duration::from_secs(120);
/// How long `bwrap` and `systemd-run` get to show that they work here.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Processes the whole sandbox may have beyond a command's own limit: with none to spare, one
/// busy job would leave the daemon unable to start another command or a thread.
const SPARE_TASKS: u64 = 64;
/// Daemon log lines kept to explain a failed start.
const KEPT_LOG_LINES: usize = 4;

/// Settings for [`BwrapSandbox`]. The harness fills them in; this module reads no config.
#[derive(Debug, Clone)]
pub struct BwrapConfig {
    /// The host directory mounted read-write at `/workspace`. Must exist.
    pub workspace: PathBuf,
    /// The `breacher-sandboxd` binary on the host (it is mounted read-only into the sandbox).
    pub daemon: PathBuf,
    /// The `bwrap` binary: a path, or a name looked up in `search_path`.
    pub bwrap: PathBuf,
    /// Directories to look for `bwrap` and `systemd-run` in (the harness passes `PATH`).
    pub search_path: Vec<PathBuf>,
    /// `XDG_RUNTIME_DIR`, which `systemd-run --user` needs to reach the user's systemd. Only
    /// `systemd-run` sees it; the sandbox's environment is cleared.
    pub runtime_dir: Option<PathBuf>,
    /// Whether to run the sandbox in a cgroup v2 scope when the user's systemd allows it.
    pub cgroup: bool,
    /// Time limit for a command that asks for none.
    pub default_timeout: Duration,
    /// The most time any command gets.
    pub max_timeout: Duration,
    /// Bytes kept from each of stdout and stderr.
    pub output_cap: u64,
    /// The largest file `ReadFile` returns, and the largest content `WriteFile` accepts.
    ///
    /// This must stay comfortably below `MAX_FRAME` (8 MiB): the file content is JSON-encoded
    /// and wrapped in a frame, and worst-case escaping can expand it by up to about 6×, so the
    /// safe ceiling is roughly 1.3 MiB. The default of 1 MiB leaves ample headroom.
    pub file_cap: u64,
    /// `MemoryMax` of the scope (the whole sandbox), in bytes.
    pub memory_max: u64,
    /// `RLIMIT_NPROC` of every command; the whole sandbox may have a few more, for the daemon.
    pub pids_max: u64,
    /// `RLIMIT_DATA` of every command, in bytes.
    pub data_max: u64,
    /// `RLIMIT_FSIZE` of every command, in bytes.
    pub file_size_max: u64,
    /// `RLIMIT_NOFILE` of every command.
    pub open_files_max: u64,
    /// Limits on background jobs.
    pub jobs: JobLimits,
    /// Where checkpoints (undo) are kept, on the host, never mounted into the sandbox; `None`
    /// for none. Checkpoints and restores run on the host over the mounted directory.
    pub checkpoints: Option<crate::checkpoint::CheckpointConfig>,
    /// Language servers, run inside the sandbox: the commands to use instead of the defaults
    /// and the time limits.
    pub lsp: crate::lsp::LspConfig,
    /// A verified, extracted offensive-toolkit bundle on the host (Stage 18, #20), mounted
    /// read-only; `None` for no toolkit. The harness verifies and extracts it; see `toolkit`.
    pub toolkit: Option<PathBuf>,
    /// The engagement scope the network proxy enforces on every target connection (Stage 19, #21);
    /// `None` for no scope, where the network policy alone decides. Applied at build time and live
    /// through [`Sandbox::set_scope`](breacher_contracts::Sandbox::set_scope).
    pub scope: Option<breacher_contracts::Scope>,
    /// Tests only: names the network proxy resolves from this table instead of asking the
    /// system resolver. The harness leaves it empty.
    #[doc(hidden)]
    pub hosts: std::collections::HashMap<String, Vec<std::net::IpAddr>>,
}

impl BwrapConfig {
    /// Defaults for a workspace and daemon binary: 120 s per command (600 s at most), 64 KiB per
    /// output stream, 1 MiB files, 2 GiB of memory, 512 processes, and [`JobLimits::default`].
    pub fn new(workspace: impl Into<PathBuf>, daemon: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            daemon: daemon.into(),
            bwrap: "bwrap".into(),
            search_path: vec!["/usr/local/bin".into(), "/usr/bin".into(), "/bin".into()],
            runtime_dir: None,
            cgroup: true,
            default_timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(600),
            output_cap: 64 * 1024,
            file_cap: 1024 * 1024,
            memory_max: 2 * 1024 * 1024 * 1024,
            pids_max: 512,
            data_max: 4 * 1024 * 1024 * 1024,
            file_size_max: 1024 * 1024 * 1024,
            open_files_max: 1024,
            jobs: JobLimits::default(),
            checkpoints: None,
            lsp: crate::lsp::LspConfig::default(),
            toolkit: None,
            scope: None,
            hosts: std::collections::HashMap::new(),
        }
    }

    fn limits(&self) -> Limits {
        Limits {
            default_timeout_ms: self.default_timeout.as_millis() as u64,
            max_timeout_ms: self.max_timeout.as_millis() as u64,
            output_cap: self.output_cap,
            read_cap: self.file_cap,
            write_cap: self.file_cap,
            rlimits: Rlimits {
                nproc: self.pids_max,
                fsize: self.file_size_max,
                nofile: self.open_files_max,
                cpu_secs: self.max_timeout.as_secs().max(1),
                data: self.data_max,
            },
            background_default_timeout_ms: self.jobs.default_timeout.as_millis() as u64,
            background_max_timeout_ms: self.jobs.max_timeout.as_millis() as u64,
            background_output_cap: self.jobs.output_cap,
            max_background_jobs: self.jobs.max_running,
            job_prefix: String::new(),
            network: false,
            lsp: self.lsp.clone(),
        }
    }
}

/// Runs actions in `breacher-sandboxd` under bubblewrap.
pub struct BwrapSandbox {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for BwrapSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BwrapSandbox").field("workspace", &self.inner.workspace).finish_non_exhaustive()
    }
}

struct Inner {
    workspace: PathBuf,
    checkpoints: Option<crate::checkpoint::Checkpoints>,
    daemon: PathBuf,
    /// How the daemon is started: bubblewrap, or a container (D-175).
    launch: Launch,
    config: BwrapConfig,
    /// The live daemon. Locked only to start or replace it, never while waiting for a reply.
    conn: Mutex<Option<Arc<Conn>>>,
    /// Held while a foreground `Exec` runs, so the next one waits its turn.
    foreground: Mutex<()>,
    /// Whether the daemon reported Landlock as active.
    landlock: AtomicBool,
    /// Whether the daemon reported seccomp as active.
    seccomp: AtomicBool,
    /// Whether a daemon has answered the handshake (so `landlock` is known).
    started: AtomicBool,
    /// Events from every daemon this sandbox starts.
    events: broadcast::Sender<SandboxEvent>,
    /// Jobs started and not yet finished, with when they started, so they can be reported as
    /// finished if their daemon dies.
    jobs: Jobs,
    /// The network proxy (D-064). Its policy is the sandbox's network policy.
    proxy: Proxy,
    /// The SOCKS port the daemon bound inside the sandbox (Stage 19, #22), `0` until a daemon has
    /// answered the handshake (or if it couldn't bind one).
    socks_port: AtomicU32,
    /// Whether an engagement scope is set: target tubes and SOCKS are only offered then (#22).
    has_scope: AtomicBool,
    /// The last id given to a raw tube (#22).
    tubes: AtomicU64,
    /// Daemons started so far. Each one's job ids get a different prefix (`j1`, then `2-j1`, …),
    /// so a restarted daemon never reuses an id the agent already has.
    generation: AtomicU64,
    /// The last id given to a terminal.
    terminals: AtomicU64,
    /// The last id given to a service.
    services: AtomicU64,
    /// The protected-path rules, and the paths they kept read-only when given (#5).
    protected: StdMutex<(crate::protect::Rules, Vec<(String, PathBuf)>)>,
    /// The offensive toolkit bundle mounted read-only, when one is configured (#20).
    toolkit: Option<crate::toolkit::Toolkit>,
}

/// What starts the daemon.
enum Launch {
    /// bubblewrap, in a cgroup scope when the user's systemd can make one.
    Bwrap { bwrap: PathBuf, scope: Option<Scope>, nesting: Nesting },
    /// A podman or docker container (D-175).
    Container(crate::container::Container),
}

/// A systemd scope that works here.
struct Scope {
    systemd_run: PathBuf,
    /// `XDG_RUNTIME_DIR` for it.
    runtime_dir: Option<PathBuf>,
    /// The properties this systemd accepts.
    properties: Vec<String>,
}

impl Scope {
    /// `systemd-run` up to the command to run in the scope.
    fn command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.systemd_run);
        cmd.env_clear().args(["--user", "--scope", "--quiet", "--collect"]).args(&self.properties).arg("--");
        if let Some(dir) = &self.runtime_dir {
            cmd.env("XDG_RUNTIME_DIR", dir);
        }
        cmd
    }
}

/// What keeps the sandbox's processes from making user namespaces of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nesting {
    /// `--disable-userns`, and the daemon's seccomp filter.
    Disabled,
    /// The seccomp filter alone: this `bwrap` has no `--disable-userns` (before 0.8), or can't use
    /// it (installed setuid).
    SeccompOnly,
}

/// Containers started by this process so far, for unique names.
static CONTAINERS: AtomicU64 = AtomicU64::new(0);

/// The container a daemon runs in. Killing the engine's command doesn't stop the container, so
/// it is removed (`rm -f`) when its daemon is killed or this is dropped (a failed start too),
/// once.
struct Removal {
    container: crate::container::Container,
    name: String,
    done: AtomicBool,
}

impl Removal {
    fn remove(&self) {
        if !self.done.swap(true, Ordering::Relaxed) {
            self.container.remove(&self.name);
        }
    }
}

impl Drop for Removal {
    fn drop(&mut self) {
        self.remove();
    }
}

type Jobs = Arc<StdMutex<HashMap<JobId, Instant>>>;
type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Reply>>>>;
/// The open terminals' streams, by id.
type Terminals = Arc<StdMutex<HashMap<u64, mpsc::UnboundedSender<TerminalEvent>>>>;
/// The open services' streams, by id.
type Services = Arc<StdMutex<HashMap<u64, mpsc::UnboundedSender<ServiceEvent>>>>;

/// One running daemon.
struct Conn {
    /// bubblewrap (or `systemd-run`); killed when the connection is dropped.
    child: StdMutex<Child>,
    /// Encoded frames for the writer task, which writes each one whole.
    frames: mpsc::UnboundedSender<Vec<u8>>,
    /// Callers waiting for a reply, by request id.
    pending: Pending,
    /// Where each open terminal's output goes.
    terminals: Terminals,
    /// Where each open service's output goes.
    services: Services,
    next_id: AtomicU64,
    /// False once either pipe has failed.
    alive: Arc<AtomicBool>,
    tasks: [tokio::task::AbortHandle; 2],
    /// The daemon's container, when it runs in one.
    container: Option<Removal>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        // The container first: once the writer task or the engine's command ends, the daemon
        // sees its input close and exits, and the engine's own removal (`--rm`) would race ours.
        if let Some(container) = &self.container {
            container.remove();
        }
        self.tasks.iter().for_each(|task| task.abort());
    }
}

impl BwrapSandbox {
    /// Checks the workspace and the daemon binary exist, that `bwrap` can make a sandbox here, and
    /// whether a cgroup scope is possible. The daemon starts on first use.
    pub fn new(config: BwrapConfig) -> Result<Self, SandboxError> {
        let (bwrap, nesting) = working_bwrap(&config.bwrap, &config.search_path).map_err(SandboxError::Unavailable)?;
        let scope = if config.cgroup { probe_scope(&config) } else { None };
        Self::build(config, Launch::Bwrap { bwrap, scope, nesting })
    }

    /// Whether `bwrap` (a path, or a name looked up in `search_path`) can make a sandbox on this
    /// machine, or why not: it may be installed and still be refused by the system. Starts nothing
    /// of the agent's, and takes a moment only until it has worked once.
    pub fn check(bwrap: &Path, search_path: &[PathBuf]) -> Result<(), String> {
        working_bwrap(bwrap, search_path).map(|_| ())
    }

    /// The same daemon in a podman or docker container instead of bubblewrap (D-175). The
    /// daemon must be a static Linux build (D-176); `container` comes from
    /// [`crate::container::detect`]. Containers left by a Breacher that is gone are removed first.
    pub fn in_container(config: BwrapConfig, container: crate::container::Container) -> Result<Self, SandboxError> {
        crate::container::check_static_daemon(&config.daemon, container.arch).map_err(SandboxError::Unavailable)?;
        container.check_image().map_err(SandboxError::Unavailable)?;
        // Only Linux can tell whether a pid still runs (`/proc`); elsewhere every owner counts as
        // running, so another Breacher's container is never removed (a crashed one's stays, D-178).
        container
            .reap(&|pid| !cfg!(target_os = "linux") || std::path::Path::new("/proc").join(pid.to_string()).exists());
        Self::build(config, Launch::Container(container))
    }

    fn build(config: BwrapConfig, launch: Launch) -> Result<Self, SandboxError> {
        let workspace = config
            .workspace
            .canonicalize()
            .map_err(|err| SandboxError::Unavailable(format!("workspace {}: {err}", config.workspace.display())))?;
        if !workspace.is_dir() {
            return Err(SandboxError::Unavailable(format!("{} is not a directory", workspace.display())));
        }
        let daemon = config.daemon.canonicalize().map_err(|err| {
            SandboxError::Unavailable(format!("the sandbox daemon {}: {err}", config.daemon.display()))
        })?;
        let events = broadcast::channel(crate::events::CAPACITY).0;
        // The proxy's private directory goes where the user's runtime files do.
        let base = config.runtime_dir.clone().unwrap_or_else(std::env::temp_dir);
        let proxy = Proxy::new(&base, config.hosts.clone(), events.clone());
        let has_scope = config.scope.is_some();
        proxy.set_scope(config.scope.clone());
        // Write the intercepting proxy's CA certificate (public only) into the proxy's directory,
        // which is mounted read-only into the sandbox, so in-sandbox clients can trust the
        // intercepted TLS (Stage 19, #22). The CA private key stays on the host, in the proxy.
        if let (Some(dir), Some(pem)) = (proxy.dir(), proxy.ca_pem()) {
            if let Err(err) = std::fs::write(dir.join(CA_FILE), pem) {
                tracing::warn!(target: "breacher_sandbox", "couldn't write the intercept CA: {err}");
            }
        }
        let checkpoints =
            config.checkpoints.as_ref().map(|c| crate::checkpoint::Checkpoints::new(&workspace, c)).transpose()?;
        let toolkit = config.toolkit.as_deref().and_then(crate::toolkit::Toolkit::load);
        Ok(Self {
            inner: Arc::new(Inner {
                checkpoints,
                workspace,
                daemon,
                launch,
                config,
                conn: Mutex::new(None),
                foreground: Mutex::new(()),
                landlock: AtomicBool::new(false),
                seccomp: AtomicBool::new(false),
                started: AtomicBool::new(false),
                events,
                jobs: Jobs::default(),
                proxy,
                socks_port: AtomicU32::new(0),
                has_scope: AtomicBool::new(has_scope),
                tubes: AtomicU64::new(0),
                generation: AtomicU64::new(0),
                terminals: AtomicU64::new(0),
                services: AtomicU64::new(0),
                protected: StdMutex::default(),
                toolkit,
            }),
        })
    }

    /// Whether the sandbox runs in a cgroup v2 scope (memory and process limits for the whole
    /// sandbox), rather than with per-process rlimits only.
    pub fn has_cgroup(&self) -> bool {
        match &self.inner.launch {
            Launch::Bwrap { scope, .. } => scope.is_some(),
            // The engine puts every container in a cgroup with the memory and process limits.
            Launch::Container(_) => true,
        }
    }

    fn checkpoints(&self) -> Result<&crate::checkpoint::Checkpoints, SandboxError> {
        self.inner.checkpoints.as_ref().ok_or_else(|| SandboxError::Unsupported("checkpoints are off".into()))
    }
}

/// Finds `name` in `dirs` unless it is already a path.
fn find(name: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    if name.components().count() > 1 {
        return name.is_file().then(|| name.to_path_buf());
    }
    dirs.iter().map(|dir| dir.join(name)).find(|path| path.is_file())
}

/// The `bwrap` to use and what it can do here ([`probe_bwrap`]), or why there is none. An answer
/// that it works is kept for the life of the process; one that it doesn't isn't, since the user
/// may put it right meanwhile.
fn working_bwrap(name: &Path, search_path: &[PathBuf]) -> Result<(PathBuf, Nesting), String> {
    static WORKING: StdMutex<Vec<(PathBuf, Nesting)>> = StdMutex::new(Vec::new());
    let bwrap = find(name, search_path)
        .ok_or("bubblewrap (`bwrap`) is not installed; install it, e.g. `pacman -S bubblewrap`")?;
    let known = WORKING.lock().ok().and_then(|known| known.iter().find(|(path, _)| *path == bwrap).cloned());
    if let Some(known) = known {
        return Ok(known);
    }
    let nesting = probe_bwrap(&bwrap)?;
    if nesting == Nesting::SeccompOnly {
        tracing::warn!(
            target: "breacher_sandbox",
            "this bubblewrap can't use --disable-userns (it needs 0.8, not installed setuid): only the seccomp \
             filter keeps commands from making user namespaces"
        );
    }
    if let Ok(mut known) = WORKING.lock() {
        known.push((bwrap.clone(), nesting));
    }
    Ok((bwrap, nesting))
}

/// Runs `/bin/true` under `bwrap` with the sandbox's own namespaces, to see whether this system
/// allows them, and whether `--disable-userns` works.
fn probe_bwrap(bwrap: &Path) -> Result<Nesting, String> {
    let run = |nesting| {
        let mut probe = std::process::Command::new(bwrap);
        probe.env_clear().args(namespace_args(nesting));
        probe.args(["--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "/bin/true"]);
        let out = crate::container::output_within(&mut probe, PROBE_TIMEOUT)?;
        if out.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&out.stderr);
        let line = said.lines().find(|line| !line.trim().is_empty()).unwrap_or("no reason given");
        Err(format!("doesn't work here ({})", line.trim().chars().take(200).collect::<String>()))
    };
    let why = match run(Nesting::Disabled) {
        Ok(()) => return Ok(Nesting::Disabled),
        // Its own complaint about the flag; any other failure would only be hidden by a retry.
        Err(why) if why.contains("disable-userns") => match run(Nesting::SeccompOnly) {
            Ok(()) => return Ok(Nesting::SeccompOnly),
            Err(why) => why,
        },
        Err(why) => why,
    };
    let restricted = std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns");
    let hint = if restricted.is_ok_and(|on| on.trim() == "1") {
        "; AppArmor blocks user namespaces on this system until bwrap has a profile that allows them \
         (see \"Ubuntu\" in sandbox/README.md)"
    } else {
        ""
    };
    Err(format!("bubblewrap is installed, but {} {why}{hint}", bwrap.display()))
}

/// The `bwrap` arguments that take the sandbox out of the host's namespaces.
fn namespace_args(nesting: Nesting) -> Vec<&'static str> {
    let mut args = vec!["--unshare-all", "--unshare-user"];
    if nesting == Nesting::Disabled {
        args.push("--disable-userns");
    }
    args.extend(["--die-with-parent", "--new-session", "--cap-drop", "ALL"]);
    args
}

/// The scope `systemd-run --user --scope` can make here, with the limits we need. It runs
/// `/bin/true` (never anything of the agent's).
fn probe_scope(config: &BwrapConfig) -> Option<Scope> {
    let systemd_run = find(Path::new("systemd-run"), &config.search_path)?;
    // Only the process the kernel picks dies on OOM, not the whole scope (systemd's default `stop`
    // would take the daemon down with it). Before systemd 253 a scope has no such property: then
    // without it, since the limits matter more.
    [Some("OOMPolicy=continue"), None].into_iter().find_map(|policy| {
        let limits = [
            format!("MemoryMax={}", config.memory_max),
            "MemorySwapMax=0".into(),
            format!("TasksMax={}", config.pids_max.saturating_add(SPARE_TASKS)),
        ];
        let properties = limits.into_iter().chain(policy.map(String::from)).flat_map(|p| ["-p".into(), p]).collect();
        let scope = Scope { systemd_run: systemd_run.clone(), runtime_dir: config.runtime_dir.clone(), properties };
        let out = crate::container::output_within(scope.command().arg("/bin/true"), PROBE_TIMEOUT);
        out.is_ok_and(|out| out.status.success()).then_some(scope)
    })
}

impl Inner {
    /// The `bwrap` arguments, up to and including the daemon path.
    fn bwrap_args(&self, nesting: Nesting) -> Vec<String> {
        let mut args: Vec<String> = namespace_args(nesting).into_iter().map(str::to_owned).collect();
        args.extend(
            [
                "--hostname",
                "breacher",
                "--clearenv",
                "--setenv",
                "PATH",
                "/usr/local/bin:/usr/bin:/bin",
                "--setenv",
                "HOME",
                "/tmp",
                "--setenv",
                "LANG",
                "C.UTF-8",
                "--setenv",
                "TERM",
                "dumb",
                "--ro-bind",
                "/usr",
                "/usr",
            ]
            .map(str::to_owned),
        );
        // Merged-/usr systems have these as symlinks into /usr; older ones as directories.
        for top in ["bin", "sbin", "lib", "lib32", "lib64"] {
            let host = Path::new("/").join(top);
            if let Ok(target) = std::fs::read_link(&host) {
                args.extend(["--symlink".into(), target.to_string_lossy().into_owned(), host_str(&host)]);
            } else if host.is_dir() {
                args.extend(["--ro-bind".into(), host_str(&host), host_str(&host)]);
            }
        }
        for name in ETC {
            let path = format!("/etc/{name}");
            args.extend(["--ro-bind-try".into(), path.clone(), path]);
        }
        args.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"].map(str::to_owned));
        // The terminal's home (D-066): only the user's shell may read or write it, so the agent
        // can't plant start-up files there or read its history.
        args.extend(["--tmpfs".into(), TERMINAL_HOME.into(), "--bind".into()]);
        args.extend([host_str(&self.workspace), "/workspace".into(), "--chdir".into(), "/workspace".into()]);
        args.extend(self.protected_mounts());
        if let Some(toolkit) = &self.toolkit {
            // Read-only, so nothing the agent runs can change a tool; its bin wins on PATH over the
            // base one, and the later --setenv replaces the one set above.
            args.extend(["--ro-bind".into(), host_str(toolkit.root()), crate::toolkit::INSIDE.into()]);
            args.extend([
                "--setenv".into(),
                "PATH".into(),
                format!("{}/bin:/usr/local/bin:/usr/bin:/bin", crate::toolkit::INSIDE),
            ]);
        }
        args.extend(["--ro-bind".into(), host_str(&self.daemon), DAEMON_INSIDE.into()]);
        if let Some(dir) = self.proxy.dir() {
            args.extend(["--ro-bind".into(), host_str(dir), PROXY_INSIDE.into()]);
        }
        args.push(DAEMON_INSIDE.into());
        args
    }

    /// The mounts that keep protected paths (#5): each directory above one bound over itself,
    /// shallowest first, so it can't be renamed or removed; then each path read-only. `-try`,
    /// because a path removed on the host since the rules were given has nothing to keep. A path
    /// that now goes through a symbolic link is left out (and logged): no sandbox process runs
    /// while the daemon starts, so what is checked here is what bubblewrap mounts.
    fn protected_mounts(&self) -> Vec<String> {
        let (pinned, kept) = self.protected_paths();
        let mut args = Vec::new();
        for above in pinned {
            let host = host_str(&self.workspace.join(&above));
            args.extend(["--bind-try".into(), host, format!("/workspace/{above}")]);
        }
        for (rel, host) in kept {
            args.extend(["--ro-bind-try".into(), host_str(&host), format!("/workspace/{rel}")]);
        }
        args
    }

    /// The protected paths to mount: the directories above them (relative), shallowest first,
    /// and each path with its host path. Paths that now go through a symbolic link are left out.
    fn protected_paths(&self) -> (Vec<String>, Vec<(String, PathBuf)>) {
        let protected = self.protected.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let kept: Vec<(String, PathBuf)> = protected
            .1
            .iter()
            .filter(|(rel, _)| {
                let linkless = crate::protect::linkless(&self.workspace, rel);
                if !linkless {
                    tracing::warn!(
                        target: "breacher_sandbox",
                        "a protected path is missing or goes through a symbolic link now, so it isn't mounted \
                         read-only: {rel}"
                    );
                }
                linkless
            })
            .cloned()
            .collect();
        let mut pinned: Vec<String> = Vec::new();
        for (rel, _) in &kept {
            let parts: Vec<&str> = rel.split('/').collect();
            for depth in 1..parts.len() {
                let above = parts[..depth].join("/");
                if !pinned.contains(&above) {
                    pinned.push(above);
                }
            }
        }
        (pinned, kept)
    }

    /// What a container run mounts and limits (D-175): the workspace, the protected paths as
    /// bubblewrap mounts them, the daemon and the proxy's directory read-only.
    fn container_run(&self, name: String) -> crate::container::Run {
        use crate::container::Bind;
        let mut binds = vec![Bind { host: self.workspace.clone(), inside: "/workspace".into(), read_only: false }];
        let (pinned, kept) = self.protected_paths();
        for above in pinned {
            let inside = format!("/workspace/{above}");
            binds.push(Bind { host: self.workspace.join(&above), inside, read_only: false });
        }
        for (rel, host) in kept {
            binds.push(Bind { host, inside: format!("/workspace/{rel}"), read_only: true });
        }
        binds.push(Bind { host: self.daemon.clone(), inside: DAEMON_INSIDE.into(), read_only: true });
        if let Some(dir) = self.proxy.dir() {
            binds.push(Bind { host: dir.to_path_buf(), inside: PROXY_INSIDE.into(), read_only: true });
        }
        crate::container::Run {
            name,
            user: crate::container::owner_of(&self.workspace),
            binds,
            memory: self.config.memory_max,
            pids: self.config.pids_max.saturating_add(SPARE_TASKS),
            daemon: DAEMON_INSIDE.into(),
            tmpfs: vec!["/tmp".into(), TERMINAL_HOME.into()],
        }
    }

    /// Starts the daemon and does the handshake.
    async fn spawn(&self) -> Result<Conn, SandboxError> {
        let mut removal = None;
        let mut cmd = match &self.launch {
            Launch::Bwrap { bwrap, scope: Some(scope), nesting } => {
                let mut cmd = Command::from(scope.command());
                cmd.arg(bwrap).args(self.bwrap_args(*nesting));
                cmd
            }
            Launch::Bwrap { bwrap, scope: None, nesting } => {
                let mut cmd = Command::new(bwrap);
                cmd.env_clear().args(self.bwrap_args(*nesting));
                cmd
            }
            Launch::Container(container) => {
                let n = CONTAINERS.fetch_add(1, Ordering::Relaxed) + 1;
                let name = crate::container::name(std::process::id(), n);
                let args = container.run_args(&self.container_run(name.clone())).map_err(SandboxError::Unavailable)?;
                let mut cmd = Command::from(container.command());
                cmd.args(args);
                removal = Some(Removal { container: container.clone(), name, done: AtomicBool::new(false) });
                cmd
            }
        };
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let mut child =
            cmd.spawn().map_err(|err| SandboxError::Unavailable(format!("could not start the sandbox: {err}")))?;
        let (Some(mut stdin), Some(mut stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(SandboxError::Unavailable("bubblewrap started without pipes".into()));
        };
        let recent = Arc::new(StdMutex::new(VecDeque::new()));
        tokio::spawn(forward_logs(stderr, Arc::clone(&recent)));

        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let mut limits = self.config.limits();
        limits.job_prefix = if generation == 1 { String::new() } else { format!("{generation}-") };
        limits.network = self.proxy.policy() != NetworkPolicy::Off;
        if let Launch::Container(container) = &self.launch {
            // A container without a user namespace of its own (rootful docker) shares the host's
            // count of the user's processes, so an `RLIMIT_NPROC` would count the user's desktop
            // too: the engine's `--pids-limit` caps the container's processes instead (D-175).
            // Rootless podman has its own namespace, where the limit counts the sandbox alone.
            if !container.rootless {
                limits.rlimits.nproc = u64::MAX;
            }
        }
        if limits.network {
            self.proxy.serve().map_err(SandboxError::Unavailable)?;
        }
        let hello = async {
            write_frame(&mut stdin, &ToDaemon::Hello { version: VERSION, limits }).await?;
            read_frame::<_, FromDaemon>(&mut stdout).await
        };
        let failure = |why: String| {
            let logs: Vec<String> = recent.lock().map(|l| l.iter().cloned().collect()).unwrap_or_default();
            let logs = if logs.is_empty() { String::new() } else { format!(" ({})", logs.join("; ")) };
            SandboxError::Unavailable(format!("the sandbox did not start: {why}{logs}"))
        };
        match tokio::time::timeout(START_TIMEOUT, hello).await {
            Ok(Ok(FromDaemon::Hello { version, layers, socks })) if version == VERSION => {
                self.landlock.store(layers.landlock, Ordering::Relaxed);
                self.seccomp.store(layers.seccomp, Ordering::Relaxed);
                self.socks_port.store(u32::from(socks.unwrap_or(0)), Ordering::Relaxed);
                self.started.store(true, Ordering::Relaxed);
            }
            Ok(Ok(FromDaemon::Hello { version, .. })) => {
                return Err(failure(format!("daemon speaks version {version}")));
            }
            Ok(Ok(other)) => return Err(failure(format!("unexpected first message {other:?}"))),
            Ok(Err(err)) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                return Err(failure(err.to_string()));
            }
            Err(_) => return Err(failure("no answer to the handshake".into())),
        }

        let pending = Pending::default();
        let terminals = Terminals::default();
        let services = Services::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (frames, outgoing) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_frames(stdin, outgoing, Arc::clone(&alive)));
        let reader = tokio::spawn(read_frames(
            stdout,
            Arc::clone(&pending),
            Arc::clone(&alive),
            self.events.clone(),
            Arc::clone(&self.jobs),
            Arc::clone(&terminals),
            Arc::clone(&services),
        ));
        Ok(Conn {
            child: StdMutex::new(child),
            frames,
            pending,
            terminals,
            services,
            next_id: AtomicU64::new(1),
            alive,
            tasks: [writer.abort_handle(), reader.abort_handle()],
            container: removal,
        })
    }

    /// The live daemon, started (or restarted) if needed.
    async fn connect(&self) -> Result<Arc<Conn>, SandboxError> {
        let mut slot = self.conn.lock().await;
        if let Some(conn) = slot.as_ref().filter(|conn| conn.usable()) {
            return Ok(Arc::clone(conn));
        }
        // A dead daemon took its jobs with it.
        if slot.take().is_some() {
            report_lost(&self.jobs, &self.events);
        }
        let conn = Arc::new(self.spawn().await?);
        *slot = Some(Arc::clone(&conn));
        Ok(conn)
    }

    /// The live daemon, if there is one; never starts one.
    async fn current(&self) -> Option<Arc<Conn>> {
        self.conn.lock().await.as_ref().filter(|conn| conn.usable()).cloned()
    }

    /// Kills `conn` if it is still the live daemon, so the next call starts a fresh one.
    async fn discard(&self, conn: &Arc<Conn>) {
        let mut slot = self.conn.lock().await;
        if slot.as_ref().is_some_and(|live| Arc::ptr_eq(live, conn)) {
            *slot = None;
            conn.kill();
            report_lost(&self.jobs, &self.events);
        }
    }

    /// Sends `op` to the live daemon (starting one if needed) and waits up to `limit` for the
    /// reply.
    async fn request(&self, op: Op, limit: Duration) -> Result<Reply, SandboxError> {
        let conn = self.connect().await?;
        self.request_on(&conn, op, limit).await
    }

    /// Asks for a repo map and waits up to `limit`. A map that takes longer is given up alone: it
    /// says nothing about the daemon, whose jobs and terminal go on. Dropping the call tells the
    /// daemon to stop building it.
    async fn map(&self, id: ActionId, action: SandboxAction, limit: Duration) -> Result<Observation, SandboxError> {
        let started = Instant::now();
        let conn = self.connect().await?;
        let mut call = conn.call(Op::Action { action })?;
        let Ok(reply) = tokio::time::timeout(limit, &mut call.reply).await else {
            let message = format!("the repo map took more than {} s, so it was given up", limit.as_secs_f64());
            return Ok(Observation::failed(id, message));
        };
        call.answered = true;
        let Ok(reply) = reply else {
            self.discard(&conn).await;
            return Err(SandboxError::Unavailable("the sandbox daemon stopped".into()));
        };
        observed(id, reply, started.elapsed().as_millis() as u64, limit, Vec::new())
    }

    /// Sends `op` to `conn` and waits up to `limit` for the reply. A daemon that dies or stops
    /// answering is discarded.
    async fn request_on(&self, conn: &Arc<Conn>, op: Op, limit: Duration) -> Result<Reply, SandboxError> {
        let mut call = conn.call(op)?;
        let reply = tokio::time::timeout(limit, &mut call.reply).await;
        call.answered = true;
        match reply {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => {
                self.discard(conn).await;
                Err(SandboxError::Unavailable("the sandbox daemon stopped".into()))
            }
            Err(_) => {
                self.discard(conn).await;
                Err(SandboxError::Unavailable("the sandbox daemon stopped answering".into()))
            }
        }
    }
}

impl Conn {
    fn usable(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
            && self.child.lock().is_ok_and(|mut child| matches!(child.try_wait(), Ok(None)))
    }

    fn kill(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(container) = &self.container {
            container.remove();
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.start_kill();
        }
    }

    /// Queues a request; the returned call cancels it if dropped before its reply.
    fn call(self: &Arc<Self>, op: Op) -> Result<Call, SandboxError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = encode(&ToDaemon::Request { id, op }).map_err(gone)?;
        let (tx, reply) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, tx);
        }
        self.frames.send(frame).map_err(|_| gone("its input is closed"))?;
        Ok(Call { conn: Arc::clone(self), id, reply, answered: false })
    }

    /// Queues a request nobody waits for (its answer is dropped). Synchronous.
    fn send_only(&self, op: Op) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(frame) = encode(&ToDaemon::Request { id, op }) {
            let _ = self.frames.send(frame);
        }
    }
}

/// A request waiting for its reply.
struct Call {
    conn: Arc<Conn>,
    id: u64,
    reply: oneshot::Receiver<Reply>,
    answered: bool,
}

impl Drop for Call {
    /// A caller that went away cancels its request (the daemon still answers it, to no one).
    /// Synchronous, so it works without a runtime.
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        if let Ok(mut pending) = self.conn.pending.lock() {
            pending.remove(&self.id);
        }
        if let Ok(frame) = encode(&ToDaemon::Cancel { id: self.id }) {
            let _ = self.conn.frames.send(frame);
        }
    }
}

/// Writes queued frames, each one whole.
async fn write_frames(
    mut stdin: tokio::process::ChildStdin,
    mut frames: mpsc::UnboundedReceiver<Vec<u8>>,
    alive: Arc<AtomicBool>,
) {
    while let Some(frame) = frames.recv().await {
        if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
    alive.store(false, Ordering::Relaxed);
}

/// Routes replies to their callers and events to subscribers until the daemon's output ends,
/// then fails the waiting callers and reports the daemon's jobs as finished.
async fn read_frames(
    mut stdout: ChildStdout,
    pending: Pending,
    alive: Arc<AtomicBool>,
    events: broadcast::Sender<SandboxEvent>,
    jobs: Jobs,
    terminals: Terminals,
    services: Services,
) {
    loop {
        match read_frame::<_, FromDaemon>(&mut stdout).await {
            Ok(FromDaemon::Reply { id, reply }) => {
                // Recorded here, in frame order, so the job's `JobFinished` (which the daemon
                // sends after this reply) always finds it.
                if let Reply::Outcome { outcome: Outcome::Started { job }, .. } = &reply {
                    if let Ok(mut jobs) = jobs.lock() {
                        jobs.insert(job.clone(), Instant::now());
                    }
                }
                let waiting = pending.lock().ok().and_then(|mut pending| pending.remove(&id));
                if let Some(tx) = waiting {
                    let _ = tx.send(reply);
                }
            }
            Ok(FromDaemon::Event { event }) => {
                if let SandboxEvent::JobFinished { job, .. } = &event {
                    if let Ok(mut jobs) = jobs.lock() {
                        jobs.remove(job);
                    }
                }
                let _ = events.send(event);
            }
            Ok(FromDaemon::TerminalOutput { terminal, data }) => {
                if let Some(tx) = terminals.lock().ok().and_then(|open| open.get(&terminal).cloned()) {
                    let _ = tx.send(TerminalEvent::Output(data));
                }
            }
            Ok(FromDaemon::TerminalClosed { terminal, reason }) => {
                if let Some(tx) = terminals.lock().ok().and_then(|mut open| open.remove(&terminal)) {
                    let _ = tx.send(TerminalEvent::Closed { reason });
                }
            }
            Ok(FromDaemon::ServiceOutput { service, data }) => {
                if let Some(tx) = services.lock().ok().and_then(|open| open.get(&service).cloned()) {
                    let _ = tx.send(ServiceEvent::Output(data));
                }
            }
            Ok(FromDaemon::ServiceClosed { service, reason }) => {
                if let Some(tx) = services.lock().ok().and_then(|mut open| open.remove(&service)) {
                    let _ = tx.send(ServiceEvent::Closed { reason });
                }
            }
            Ok(FromDaemon::Hello { .. }) => {}
            Err(err) => {
                tracing::debug!(target: "breacher_sandbox", "the sandbox daemon's output ended: {err}");
                break;
            }
        }
    }
    alive.store(false, Ordering::Relaxed);
    if let Ok(mut pending) = pending.lock() {
        pending.clear();
    }
    report_lost(&jobs, &events);
    // A terminal can't outlive its daemon.
    let open: Vec<_> = terminals.lock().map(|mut open| open.drain().collect()).unwrap_or_default();
    for (_, tx) in open {
        let _ = tx.send(TerminalEvent::Closed { reason: "the sandbox stopped".into() });
    }
    // Neither can a service.
    let open: Vec<_> = services.lock().map(|mut open| open.drain().collect()).unwrap_or_default();
    for (_, tx) in open {
        let _ = tx.send(ServiceEvent::Closed { reason: "the sandbox stopped".into() });
    }
}

/// The user's terminal in the daemon (D-066).
struct BwrapTerminal {
    /// The daemon it runs in. Weak: an open terminal doesn't keep a discarded daemon alive.
    conn: Weak<Conn>,
    id: u64,
    /// Set once `close` was called, so dropping it doesn't ask again.
    closed: AtomicBool,
}

impl BwrapTerminal {
    /// Sends `op` and waits for the answer (up to `limit`). A terminal that doesn't answer in
    /// time isn't a reason to discard the daemon.
    async fn ask(&self, op: Op, limit: Option<Duration>) -> Result<(), SandboxError> {
        let ended = || SandboxError::Unavailable("the terminal has ended".into());
        let conn = self.conn.upgrade().ok_or_else(ended)?;
        let mut call = conn.call(op)?;
        let reply = match limit {
            Some(limit) => tokio::time::timeout(limit, &mut call.reply)
                .await
                .map_err(|_| SandboxError::Unavailable("the terminal didn't answer".into()))?,
            None => (&mut call.reply).await,
        };
        call.answered = true;
        match reply.map_err(|_| ended())? {
            Reply::Done => Ok(()),
            Reply::Error { message } => Err(SandboxError::Unavailable(message)),
            other => Err(SandboxError::Unavailable(format!("unexpected answer: {other:?}"))),
        }
    }
}

#[async_trait]
impl Terminal for BwrapTerminal {
    async fn write(&self, input: &[u8]) -> Result<(), SandboxError> {
        // Answered once the PTY took it, which waits while the shell isn't reading.
        self.ask(Op::TerminalInput { terminal: self.id, data: input.to_vec() }, None).await
    }

    async fn resize(&self, size: TerminalSize) -> Result<(), SandboxError> {
        self.ask(Op::TerminalResize { terminal: self.id, size }, Some(QUICK_TIMEOUT)).await
    }

    async fn close(&self) -> Result<(), SandboxError> {
        self.closed.store(true, Ordering::Relaxed);
        match self.ask(Op::TerminalClose { terminal: self.id }, Some(QUICK_TIMEOUT)).await {
            // Gone with its daemon: nothing left to end.
            Err(SandboxError::Unavailable(why)) if why == "the terminal has ended" => Ok(()),
            other => other,
        }
    }
}

impl Drop for BwrapTerminal {
    /// Asks the daemon to end it, without waiting (no runtime needed).
    fn drop(&mut self) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        if let Some(conn) = self.conn.upgrade() {
            conn.send_only(Op::TerminalClose { terminal: self.id });
        }
    }
}

/// A terminal's events, acknowledging each chunk of output to the daemon as it is consumed.
fn terminal_events(
    rx: mpsc::UnboundedReceiver<TerminalEvent>,
    frames: mpsc::UnboundedSender<Vec<u8>>,
    terminal: u64,
) -> BoxStream<'static, TerminalEvent> {
    Box::pin(futures::stream::unfold((rx, frames), move |(mut rx, frames)| async move {
        let event = rx.recv().await?;
        if let TerminalEvent::Output(data) = &event {
            let bytes = u32::try_from(data.len()).unwrap_or(u32::MAX);
            if let Ok(frame) = encode(&ToDaemon::TerminalAck { terminal, bytes }) {
                let _ = frames.send(frame);
            }
        }
        Some((event, (rx, frames)))
    }))
}

/// A service in the daemon (D-147).
struct BwrapService {
    /// The daemon it runs in. Weak: an open service doesn't keep a discarded daemon alive.
    conn: Weak<Conn>,
    id: u64,
    /// Set once `close` was called, so dropping it doesn't ask again.
    closed: AtomicBool,
}

impl BwrapService {
    /// Sends `op` and waits for the answer (up to `limit`). A service that doesn't answer
    /// in time isn't a reason to discard the daemon.
    async fn ask(&self, op: Op, limit: Option<Duration>) -> Result<(), SandboxError> {
        let ended = || SandboxError::Unavailable("the service has ended".into());
        let conn = self.conn.upgrade().ok_or_else(ended)?;
        let mut call = conn.call(op)?;
        let reply = match limit {
            Some(limit) => tokio::time::timeout(limit, &mut call.reply)
                .await
                .map_err(|_| SandboxError::Unavailable("the service didn't answer".into()))?,
            None => (&mut call.reply).await,
        };
        call.answered = true;
        match reply.map_err(|_| ended())? {
            Reply::Done => Ok(()),
            Reply::Error { message } => Err(SandboxError::Unavailable(message)),
            other => Err(SandboxError::Unavailable(format!("unexpected answer: {other:?}"))),
        }
    }
}

#[async_trait]
impl Service for BwrapService {
    async fn write(&self, bytes: &[u8]) -> Result<(), SandboxError> {
        // Answered once the service took it, which waits while it isn't reading.
        self.ask(Op::ServiceInput { service: self.id, data: bytes.to_vec() }, None).await
    }

    async fn close(&self) -> Result<(), SandboxError> {
        self.closed.store(true, Ordering::Relaxed);
        match self.ask(Op::ServiceClose { service: self.id }, Some(QUICK_TIMEOUT)).await {
            // Gone with its daemon: nothing left to end.
            Err(SandboxError::Unavailable(why)) if why == "the service has ended" => Ok(()),
            other => other,
        }
    }
}

impl Drop for BwrapService {
    /// Asks the daemon to end it, without waiting (no runtime needed).
    fn drop(&mut self) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        if let Some(conn) = self.conn.upgrade() {
            conn.send_only(Op::ServiceClose { service: self.id });
        }
    }
}

/// A service's events, acknowledging each chunk of output to the daemon as it is consumed.
fn service_events(
    rx: mpsc::UnboundedReceiver<ServiceEvent>,
    frames: mpsc::UnboundedSender<Vec<u8>>,
    service: u64,
) -> BoxStream<'static, ServiceEvent> {
    Box::pin(futures::stream::unfold((rx, frames), move |(mut rx, frames)| async move {
        let event = rx.recv().await?;
        if let ServiceEvent::Output(data) = &event {
            let bytes = u32::try_from(data.len()).unwrap_or(u32::MAX);
            if let Ok(frame) = encode(&ToDaemon::ServiceAck { service, bytes }) {
                let _ = frames.send(frame);
            }
        }
        Some((event, (rx, frames)))
    }))
}

/// Reports every job still running as finished (killed): their daemon is gone.
fn report_lost(jobs: &Jobs, events: &broadcast::Sender<SandboxEvent>) {
    let lost: Vec<(JobId, Instant)> = jobs.lock().map(|mut jobs| jobs.drain().collect()).unwrap_or_default();
    for (job, started) in lost {
        let ran = started.elapsed();
        let status = format!("job {job} was lost after {:.1} s: the sandbox stopped", ran.as_secs_f64());
        let duration_ms = ran.as_millis() as u64;
        let _ = events.send(SandboxEvent::JobFinished { job, exit_code: None, duration_ms, truncated: false, status });
    }
}

fn gone(err: impl std::fmt::Display) -> SandboxError {
    SandboxError::Unavailable(format!("the sandbox daemon stopped: {err}"))
}

fn host_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Forwards the daemon's (and bubblewrap's) stderr to `tracing`, keeping the last few lines to
/// explain a failed start. The daemon only logs metadata.
async fn forward_logs(stderr: tokio::process::ChildStderr, recent: Arc<StdMutex<VecDeque<String>>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line: String = line.chars().filter(|c| !c.is_control()).take(300).collect();
        tracing::debug!(target: "breacher_sandboxd", "{line}");
        if let Ok(mut recent) = recent.lock() {
            if recent.len() == KEPT_LOG_LINES {
                recent.pop_front();
            }
            recent.push_back(line);
        }
    }
}

/// The daemon's answer to an action, as an observation. `limit` is a foreground command's.
fn observed(
    id: ActionId,
    reply: Reply,
    duration_ms: u64,
    limit: Duration,
    network: Vec<NetRequest>,
) -> Result<Observation, SandboxError> {
    match reply {
        Reply::Outcome { outcome, truncated } => {
            Ok(Observation { action_id: id, outcome, duration_ms, truncated, network, warnings: Vec::new() })
        }
        Reply::Timeout { stdout, stderr, .. } if stdout.is_empty() && stderr.is_empty() => Err(SandboxError::Timeout),
        Reply::Timeout { stdout, stderr, truncated } => {
            let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
            let stopped = Observation::timed_out(id, stdout, stderr, limit_ms);
            Ok(Observation { duration_ms, truncated, network, ..stopped })
        }
        // Stopped by a concurrent `reset`.
        Reply::Cancelled => {
            Ok(Observation { duration_ms, ..Observation::failed(id, "the command was stopped by a reset") })
        }
        Reply::Done | Reply::Port { .. } => Ok(Observation::new(id, Outcome::Failed { message: "no result".into() })),
        Reply::Error { message } => Err(SandboxError::Unavailable(message)),
    }
}

#[async_trait]
impl Sandbox for BwrapSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        let landlock = self.inner.landlock.load(Ordering::Relaxed);
        let seccomp = self.inner.seccomp.load(Ordering::Relaxed);
        let mut backend = if let Launch::Container(container) = &self.inner.launch {
            container.backend_name()
        } else if self.has_cgroup() {
            "bubblewrap".to_string()
        } else {
            "bubblewrap (rlimits only, no cgroup)".to_string()
        };
        if let Launch::Bwrap { nesting: Nesting::SeccompOnly, .. } = self.inner.launch {
            backend.push_str(" (no --disable-userns)");
        }
        if !landlock {
            backend.push_str(" (no Landlock)");
        }
        if !seccomp {
            backend.push_str(" (no seccomp)");
        }
        SandboxCapabilities {
            backend,
            // Isolated only when namespaces, Landlock and seccomp are all active.
            isolated: landlock && seccomp,
            network: NetworkAccess::Controlled(self.inner.proxy.policy()),
            jobs: true,
            // Not once the daemon has said Landlock isn't there: the agent's commands couldn't be
            // kept away from the terminal (D-066).
            terminal: landlock || !self.inner.started.load(Ordering::Relaxed),
            checkpoints: self.inner.checkpoints.is_some(),
            lsp: true,
            services: landlock || !self.inner.started.load(Ordering::Relaxed),
            toolkit: self.inner.toolkit.as_ref().map(|t| t.ids().to_vec()).unwrap_or_default(),
            actions: {
                // The intercepting-proxy actions (#22) are offered only while an engagement scope is set.
                let scoped = self.inner.has_scope.load(Ordering::Relaxed);
                SandboxActionKind::ALL.into_iter().filter(|kind| !kind.needs_proxy() || scoped).collect()
            },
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

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        let started = Instant::now();
        let config = &self.inner.config;
        if let SandboxAction::RepoMap { .. } = action {
            return self.inner.map(id, action, MAP_TIMEOUT).await;
        }
        // The intercepting-proxy actions (#22) are answered host-side, not in the daemon, and only
        // while an engagement scope is set (otherwise there is nothing to intercept).
        if matches!(action, SandboxAction::Intercepted | SandboxAction::Replay { .. }) {
            if !self.inner.has_scope.load(Ordering::Relaxed) {
                return Err(SandboxError::Unsupported("no engagement scope: the intercepting proxy is off".into()));
            }
            return match action {
                SandboxAction::Intercepted => {
                    let exchanges = self.intercepted().await?;
                    let content = serde_json::to_string(&exchanges).unwrap_or_else(|_| "[]".into());
                    Ok(Observation::new(id, breacher_contracts::Outcome::Text { content }))
                }
                SandboxAction::Replay { request } => {
                    let exchange = self.replay(request).await?;
                    let content = serde_json::to_string(&exchange).unwrap_or_else(|_| "{}".into());
                    Ok(Observation::new(id, breacher_contracts::Outcome::Text { content }))
                }
                _ => unreachable!("guarded by the matches! above"),
            };
        }
        let (limit, foreground) = match &action {
            SandboxAction::Exec { timeout_ms, background: false, .. } => {
                let asked = timeout_ms.map_or(config.default_timeout, Duration::from_millis);
                (asked.min(config.max_timeout) + GRACE, true)
            }
            SandboxAction::WriteFile { content, .. } if content.len() as u64 > config.file_cap => {
                let message =
                    format!("the content is too large to write ({} bytes, limit {})", content.len(), config.file_cap);
                return Ok(Observation::failed(id, message));
            }
            SandboxAction::Patch { edits, .. }
                if edits.iter().map(|e| e.search.len() + e.replace.len()).sum::<usize>() as u64 > config.file_cap =>
            {
                let message = format!("the patch is too large (its edits pass {} bytes)", config.file_cap);
                return Ok(Observation::failed(id, message));
            }
            SandboxAction::WriteFile { path, .. } | SandboxAction::Patch { path, .. } => {
                let refused = self.inner.protected.lock().map(|p| p.0.refuse(&self.inner.workspace, path));
                if let Ok(Some(why)) = refused {
                    return Ok(Observation::failed(id, why));
                }
                (QUICK_TIMEOUT, false)
            }
            _ if action.is_lsp() => {
                let lsp = &config.lsp;
                (lsp.start_timeout + lsp.settle_timeout + lsp.request_timeout + GRACE, false)
            }
            _ => (QUICK_TIMEOUT, false),
        };
        let _turn = if foreground { Some(self.inner.foreground.lock().await) } else { None };
        if foreground {
            self.inner.proxy.begin_foreground();
        }
        let reply = self.inner.request(Op::Action { action }, limit).await;
        let network = if foreground { self.inner.proxy.end_foreground().await } else { Vec::new() };
        let duration_ms = started.elapsed().as_millis() as u64;
        observed(id, reply?, duration_ms, limit.saturating_sub(GRACE), network)
    }

    async fn health(&self) -> Result<(), SandboxError> {
        match self.inner.request(Op::Ping, QUICK_TIMEOUT).await? {
            Reply::Done => Ok(()),
            other => Err(SandboxError::Unavailable(format!("unexpected answer to a ping: {other:?}"))),
        }
    }

    /// Works out the read-only mounts, then restarts a running daemon so they apply: its jobs
    /// and the user's terminal end with it (D-080).
    async fn protect(&self, rules: Vec<String>) -> Result<Protection, SandboxError> {
        // The running daemon goes first: none of its commands may change the workspace while it
        // is walked (a directory swapped for a link between the walk and the restart).
        if let Some(conn) = self.inner.current().await {
            self.inner.discard(&conn).await;
        }
        let root = self.inner.workspace.clone();
        let walked = rules.clone();
        let plan =
            tokio::task::spawn_blocking(move || crate::protect::plan(&root, &walked, ProtectionKind::ReadOnlyMounts))
                .await
                .map_err(|err| SandboxError::Other(format!("looking for protected paths failed: {err}")))?;
        let rules = crate::protect::Rules::new(rules);
        if let Some(checkpoints) = &self.inner.checkpoints {
            checkpoints.set_protected(rules.clone());
        }
        *self.inner.protected.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = (rules, plan.kept);
        // One started meanwhile (an action, the terminal) has the old mounts.
        if let Some(conn) = self.inner.current().await {
            self.inner.discard(&conn).await;
        }
        Ok(plan.protection)
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        // No daemon: nothing is running.
        let Some(conn) = self.inner.current().await else { return Ok(()) };
        // If the daemon fails, discarding it has killed everything anyway.
        let _ = self.inner.request_on(&conn, Op::Reset, QUICK_TIMEOUT).await;
        Ok(())
    }

    async fn set_network(&self, policy: NetworkPolicy) -> Result<(), SandboxError> {
        let on = policy != NetworkPolicy::Off;
        if on {
            self.inner.proxy.usable().map_err(SandboxError::Unavailable)?;
            self.inner.proxy.serve().map_err(SandboxError::Unavailable)?;
        } else {
            // Refuse at once, before the daemon hears of it.
            self.inner.proxy.set_policy(NetworkPolicy::Off);
        }
        // A daemon started later reads it from the handshake.
        if let Some(conn) = self.inner.current().await {
            match self.inner.request_on(&conn, Op::Network { on }, QUICK_TIMEOUT).await? {
                Reply::Done => {}
                Reply::Error { message } => return Err(SandboxError::Unavailable(message)),
                other => return Err(SandboxError::Unavailable(format!("unexpected answer: {other:?}"))),
            }
        }
        self.inner.proxy.set_policy(policy);
        Ok(())
    }

    fn set_scope(&self, scope: Option<breacher_contracts::Scope>) {
        // Host-side only: the proxy enforces it; the daemon is not involved.
        self.inner.has_scope.store(scope.is_some(), Ordering::Relaxed);
        self.inner.proxy.set_scope(scope);
    }

    /// Opens a raw tube to an in-scope target (Stage 19, #22): a `127.0.0.1:<local_port>` inside the
    /// sandbox that forwards to `target`. Scope-checked here (in-scope only) and again on every
    /// connection by the host proxy. Tubes close on reset.
    async fn open_tube(&self, target: TubeTarget) -> Result<TubeInfo, SandboxError> {
        self.inner.proxy.tube_allowed(&target.host, target.port).map_err(SandboxError::Other)?;
        self.inner.proxy.usable().map_err(SandboxError::Unavailable)?;
        self.inner.proxy.serve().map_err(SandboxError::Unavailable)?;
        if self.inner.proxy.policy() == NetworkPolicy::Off {
            return Err(SandboxError::Other("the network is off in this session; ask the user to allow it".into()));
        }
        let tube = self.inner.tubes.fetch_add(1, Ordering::Relaxed) + 1;
        let op = Op::TubeOpen { tube, host: target.host.clone(), port: target.port };
        match self.inner.request(op, QUICK_TIMEOUT).await? {
            Reply::Port { port } => Ok(TubeInfo { local_port: port, target }),
            Reply::Error { message } => Err(SandboxError::Unavailable(message)),
            other => Err(SandboxError::Unavailable(format!("unexpected answer: {other:?}"))),
        }
    }

    /// The `127.0.0.1` SOCKS5 port inside the sandbox (Stage 19, #22), for tools driven through
    /// proxychains. `None` without an engagement scope or with the network off; each `CONNECT`
    /// is scope-checked by the host proxy.
    fn socks_port(&self) -> Option<u16> {
        if !self.inner.has_scope.load(Ordering::Relaxed) || self.inner.proxy.policy() == NetworkPolicy::Off {
            return None;
        }
        let port = self.inner.socks_port.load(Ordering::Relaxed);
        u16::try_from(port).ok().filter(|p| *p != 0)
    }

    async fn intercepted(&self) -> Result<Vec<HttpExchange>, SandboxError> {
        Ok(self.inner.proxy.intercepted())
    }

    async fn replay(&self, request: ReplayRequest) -> Result<HttpExchange, SandboxError> {
        self.inner.proxy.replay(request).await.map_err(SandboxError::Other)
    }

    fn subscribe(&self) -> BoxStream<'static, SandboxEvent> {
        crate::events::stream(self.inner.events.subscribe())
    }

    async fn open_terminal(&self, size: TerminalSize) -> Result<OpenTerminal, SandboxError> {
        let conn = self.inner.connect().await?;
        if !self.inner.landlock.load(Ordering::Relaxed) {
            return Err(SandboxError::Unsupported(
                "no terminal without Landlock: the agent's commands couldn't be kept away from it".into(),
            ));
        }
        let id = self.inner.terminals.fetch_add(1, Ordering::Relaxed) + 1;
        // Registered first, so no output can arrive before its stream exists.
        let (tx, rx) = mpsc::unbounded_channel();
        if let Ok(mut open) = conn.terminals.lock() {
            open.insert(id, tx);
        }
        let terminal = BwrapTerminal { conn: Arc::downgrade(&conn), id, closed: AtomicBool::new(false) };
        if let Err(err) = terminal.ask(Op::TerminalOpen { terminal: id, size }, Some(QUICK_TIMEOUT)).await {
            terminal.closed.store(true, Ordering::Relaxed);
            if let Ok(mut open) = conn.terminals.lock() {
                open.remove(&id);
            }
            return Err(err);
        }
        let events = terminal_events(rx, conn.frames.clone(), id);
        Ok(OpenTerminal { terminal: Box::new(terminal), events })
    }

    async fn start_service(&self, spec: ServiceSpec) -> Result<OpenService, SandboxError> {
        spec.validate().map_err(|why| SandboxError::Unavailable(format!("the service can't start: {why}")))?;
        let conn = self.inner.connect().await?;
        if !self.inner.landlock.load(Ordering::Relaxed) {
            return Err(SandboxError::Unsupported(
                "no service without Landlock: the agent's commands couldn't be kept away from it".into(),
            ));
        }
        let id = self.inner.services.fetch_add(1, Ordering::Relaxed) + 1;
        // Registered first, so no output can arrive before its stream exists.
        let (tx, rx) = mpsc::unbounded_channel();
        if let Ok(mut open) = conn.services.lock() {
            open.insert(id, tx);
        }
        let service = BwrapService { conn: Arc::downgrade(&conn), id, closed: AtomicBool::new(false) };
        if let Err(err) = service.ask(Op::ServiceOpen { service: id, spec }, Some(QUICK_TIMEOUT)).await {
            service.closed.store(true, Ordering::Relaxed);
            if let Ok(mut open) = conn.services.lock() {
                open.remove(&id);
            }
            return Err(err);
        }
        let events = service_events(rx, conn.frames.clone(), id);
        Ok(OpenService { service: Box::new(service), events })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_stopped_at_its_limit_answers_with_what_it_had_printed() {
        let answer = |stdout: &str, truncated| {
            let reply = Reply::Timeout { stdout: stdout.into(), stderr: String::new(), truncated };
            observed(ActionId::new("t"), reply, 510, Duration::from_millis(500), Vec::new())
        };
        let observation = answer("before\n", true).expect("an answer");
        let Outcome::Exec { exit_code, stdout, .. } = &observation.outcome else { panic!("{observation:?}") };
        assert_eq!((*exit_code, stdout.as_str()), (None, "before\n"));
        assert!(observation.warnings.iter().any(|w| w.contains("time limit of 0.5 s")), "{observation:?}");
        assert!(observation.truncated && observation.duration_ms == 510);
        assert_eq!(answer("", false).unwrap_err(), SandboxError::Timeout, "nothing to show");
    }

    #[test]
    fn only_a_bwrap_that_knows_the_flag_gets_disable_userns() {
        assert!(namespace_args(Nesting::Disabled).contains(&"--disable-userns"));
        let old = namespace_args(Nesting::SeccompOnly);
        assert!(!old.contains(&"--disable-userns"));
        assert!(old.contains(&"--unshare-all") && old.ends_with(&["--cap-drop", "ALL"]), "{old:?}");
    }

    /// Sandboxes with a `bwrap` and a `systemd-run` that are shell scripts.
    #[cfg(unix)]
    mod fake {
        use super::*;

        struct Bin(PathBuf);

        impl Bin {
            fn new(tag: &str) -> Self {
                let dir = std::env::temp_dir().join(format!("breacher-fake-bwrap-{tag}-{}", std::process::id()));
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }

            fn program(&self, name: &str, script: &str) {
                crate::fake_program::write(&self.0.join(name), script);
            }

            fn sandbox(&self) -> Result<BwrapSandbox, SandboxError> {
                let mut config = BwrapConfig::new(&self.0, self.0.join("bwrap"));
                config.search_path = vec![self.0.clone()];
                BwrapSandbox::new(config)
            }
        }

        impl Drop for Bin {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn a_bwrap_the_system_refuses_is_unavailable_with_its_own_reason() {
            let bin = Bin::new("refused");
            bin.program("bwrap", "echo 'bwrap: setting up uid map: Permission denied' >&2; exit 1");
            let err = bin.sandbox().unwrap_err();
            let SandboxError::Unavailable(why) = &err else { panic!("{err:?}") };
            assert!(why.contains("setting up uid map: Permission denied"), "{why}");
            assert!(why.contains("is installed, but") && !why.contains("not installed"), "{why}");
            // Put right, it works without a restart.
            bin.program("bwrap", "exit 0");
            assert_eq!(BwrapSandbox::check(Path::new("bwrap"), std::slice::from_ref(&bin.0)), Ok(()));
        }

        #[test]
        fn an_old_bwrap_is_used_without_the_flag_it_does_not_know_and_says_so() {
            let bin = Bin::new("old");
            bin.program(
                "bwrap",
                "case \"$*\" in *--disable-userns*) echo 'bwrap: Unknown option --disable-userns' >&2; exit 1;; esac",
            );
            let sandbox = bin.sandbox().unwrap();
            let Launch::Bwrap { nesting, .. } = sandbox.inner.launch else { panic!("bubblewrap") };
            assert_eq!(nesting, Nesting::SeccompOnly);
            assert!(!sandbox.inner.bwrap_args(nesting).contains(&"--disable-userns".to_string()));
            assert!(sandbox.capabilities().backend.contains("no --disable-userns"), "{:?}", sandbox.capabilities());
        }

        #[test]
        fn a_systemd_without_a_scopes_oom_policy_still_gives_the_other_limits() {
            let bin = Bin::new("systemd");
            bin.program("bwrap", "exit 0");
            bin.program("systemd-run", "case \"$*\" in *OOMPolicy*) exit 1;; esac");
            let sandbox = bin.sandbox().unwrap();
            assert!(sandbox.has_cgroup());
            let Launch::Bwrap { scope: Some(scope), .. } = &sandbox.inner.launch else { panic!("a scope") };
            // 512 for commands, and room for the daemon.
            assert!(scope.properties.contains(&"TasksMax=576".to_string()), "{:?}", scope.properties);
            assert!(scope.properties.iter().any(|p| p.starts_with("MemoryMax=")));
            assert!(!scope.properties.iter().any(|p| p.starts_with("OOMPolicy")));
        }
    }
}
