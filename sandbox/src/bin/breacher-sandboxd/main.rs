//! `breacher-sandboxd`: the sandbox daemon. It runs inside bubblewrap, speaks the framed protocol
//! in `protocol.rs` over stdin/stdout, and logs metadata (never output or command text) to
//! stderr.
//!
//! It runs as `--limited` too: that is the supervisor at the top of every job (see `exec.rs`).

#[cfg(target_os = "linux")]
#[path = "../../cut.rs"]
mod cut;
#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod files;
#[cfg(target_os = "linux")]
#[path = "../../job.rs"]
mod job;
#[cfg(target_os = "linux")]
mod jobs;
#[cfg(target_os = "linux")]
mod landlock;
#[cfg(target_os = "linux")]
#[path = "../../lsp/mod.rs"]
#[allow(dead_code, unused_imports)]
mod lsp;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
#[path = "../../patch.rs"]
mod patch;
#[cfg(target_os = "linux")]
#[path = "../../protocol.rs"]
#[allow(dead_code)]
mod protocol;
#[cfg(target_os = "linux")]
#[path = "../../repomap/mod.rs"]
mod repomap;
#[cfg(target_os = "linux")]
mod seccomp;
#[cfg(target_os = "linux")]
mod service;
#[cfg(target_os = "linux")]
mod stdio;
#[cfg(target_os = "linux")]
mod terminal;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("breacher-sandboxd only runs on Linux");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--limited") {
        let code = match (args.get(2), args.get(3).map(String::as_str), args.get(4)) {
            (Some(spec), Some("--"), Some(command)) if args.len() == 5 => exec::limited(spec, command),
            _ => {
                eprintln!("breacher-sandboxd: usage: --limited <spec> -- <command>");
                126
            }
        };
        std::process::exit(code);
    }
    // No core dumps, and no ptrace by the commands it runs (same user).
    if rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).is_err() {
        eprintln!("breacher-sandboxd: cannot set the dumpable flag");
        std::process::exit(1);
    }
    // Orphans of a job whose supervisor died come here instead of escaping to PID 1.
    if rustix::process::set_child_subreaper(Some(rustix::process::getpid())).is_err() {
        eprintln!("breacher-sandboxd: cannot become a subreaper");
        std::process::exit(1);
    }
    // Room for the network's connections. Jobs get a limit of their own.
    let files = rustix::process::getrlimit(rustix::process::Resource::Nofile).maximum;
    let _ = rustix::process::setrlimit(
        rustix::process::Resource::Nofile,
        rustix::process::Rlimit { current: files, maximum: files },
    );
    let code = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt.block_on(daemon::serve()),
        Err(err) => {
            eprintln!("breacher-sandboxd: no runtime: {err}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(target_os = "linux")]
mod daemon {
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;

    use breacher_contracts::{Outcome, SandboxAction, ServiceSpec, TerminalSize};

    use crate::files;
    use crate::job::{End, Table, Tail, decode, no_such_job};
    use crate::jobs::{self, Capture, Spec, Supervisors};
    use crate::lsp::{Files, Lsp, Spawn, Transport, on_path};
    use crate::network::{self, Forwarder, Tubes};
    use crate::protocol::{FrameError, FromDaemon, Limits, Op, Reply, Rlimits, ToDaemon, VERSION, read_frame};
    use crate::repomap;
    use crate::service::{self, Service as DaemonService};
    use crate::stdio::{self, Blocking};
    use crate::terminal::{self, Terminal};

    /// How often orphans of a dead supervisor are looked for.
    const SWEEP_EVERY: Duration = Duration::from_millis(200);
    /// The most services running at once (a session's configured servers, with room).
    const MAX_SERVICES: usize = 8;

    fn log(line: std::fmt::Arguments<'_>) {
        eprintln!("breacher-sandboxd: {line}");
    }

    pub(crate) async fn serve() -> i32 {
        // Read here, on the only thread there is yet: the threads started below then have the
        // isolation layers too.
        let mut stdin = Blocking(std::io::stdin());
        let limits = match read_frame::<_, ToDaemon>(&mut stdin).await {
            Ok(ToDaemon::Hello { version, limits }) if version == VERSION => limits,
            Ok(ToDaemon::Hello { version, .. }) => {
                log(format_args!("protocol version {version} is not {VERSION}"));
                return 2;
            }
            _ => {
                log(format_args!("no handshake"));
                return 2;
            }
        };
        let root = match files::open_root(files::WORKSPACE) {
            Ok(root) => root,
            Err(err) => {
                log(format_args!("cannot open the workspace: {err}"));
                return 3;
            }
        };
        let self_exe = match std::env::current_exe() {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(err) => {
                log(format_args!("cannot find itself: {err}"));
                return 3;
            }
        };
        // Apply the isolation layers before answering the handshake, so every
        // command inherits them. no_new_privs first.
        let nnp_ok = rustix::thread::set_no_new_privs(true).is_ok();
        let landlock_ok = crate::landlock::apply();
        let seccomp_ok = nnp_ok && crate::seccomp::apply();
        log(format_args!("layers: landlock={landlock_ok} seccomp={seccomp_ok}"));
        let layers = crate::protocol::ActiveLayers { landlock: landlock_ok, seccomp: seccomp_ok };
        let (mut inbox, out) = match (stdio::read_frames(stdin), stdio::write_frames(Blocking(std::io::stdout()))) {
            (Ok(inbox), Ok(out)) => (inbox, out),
            (Err(err), _) | (_, Err(err)) => {
                log(format_args!("cannot start a thread: {err}"));
                return 3;
            }
        };
        let supervisors = Supervisors::default();
        // Bound before the first command runs, so none can take the port first.
        let forwarder = match Forwarder::start(supervisors.clone(), limits.network).await {
            Ok(forwarder) => Some(forwarder),
            Err(err) => {
                log(format_args!("cannot listen on {}: {err}", network::PROXY));
                None
            }
        };
        // The scope-checked SOCKS proxy for target connections (Stage 19, #22), bound now so no
        // command can take its port first. The host enforces the scope on every CONNECT.
        let socks = match network::start_socks(supervisors.clone()).await {
            Ok(port) => Some(port),
            Err(err) => {
                log(format_args!("cannot start the SOCKS proxy: {err}"));
                None
            }
        };
        if out.send(FromDaemon::Hello { version: VERSION, layers, socks }).is_err() {
            return 4;
        }
        log(format_args!("ready"));

        let background =
            Table::new(limits.max_background_jobs as usize, limits.background_output_cap as usize, &limits.job_prefix);
        // A language server runs for the whole session: its CPU time is limited like a long build's.
        let mut server_rlimits = limits.rlimits;
        server_rlimits.cpu_secs = server_rlimits.cpu_secs.max(limits.background_max_timeout_ms / 1000);
        // The CA trust variables for the intercepting proxy (Stage 19, #22), built once: the CA was
        // mounted read-only into the sandbox by the host.
        let ca_env = network::ca_env();
        let spawner = DaemonSpawn {
            supervisors: supervisors.clone(),
            rlimits: server_rlimits,
            self_exe: self_exe.clone(),
            confine: landlock_ok,
            env: lasting_env(forwarder.as_ref(), &ca_env),
        };
        let lsp = Arc::new(Lsp::new(PathBuf::from(files::WORKSPACE), limits.lsp.clone(), Box::new(spawner)));
        let supervisors_for_tubes = supervisors.clone();
        let mut daemon = Daemon {
            out,
            limits,
            root: Arc::new(root),
            lsp,
            repo_map: repomap::Cache::default(),
            maps: std::collections::HashMap::new(),
            self_exe,
            supervisors,
            background,
            foreground: None,
            forwarder,
            tubes: Tubes::new(supervisors_for_tubes),
            ca_env,
            confine: landlock_ok,
            terminal: None,
            services: std::collections::HashMap::new(),
        };
        let output = daemon.out.clone();
        let mut sweep = tokio::time::interval(SWEEP_EVERY);
        loop {
            tokio::select! {
                msg = inbox.recv() => match msg {
                    Some(Ok(ToDaemon::Request { id, op })) => daemon.handle(id, op).await,
                    Some(Ok(ToDaemon::Cancel { id })) => daemon.cancel(id),
                    Some(Ok(ToDaemon::TerminalAck { terminal, bytes })) => {
                        if let Some(open) = daemon.terminal.as_ref().filter(|open| open.id == terminal) {
                            open.acknowledge(bytes);
                        }
                    }
                    Some(Ok(ToDaemon::ServiceAck { service, bytes })) => {
                        if let Some(open) = daemon.services.get(&service) {
                            open.acknowledge(bytes);
                        }
                    }
                    Some(Ok(ToDaemon::Hello { .. })) => {}
                    Some(Err(FrameError::Malformed(why))) => {
                        log(format_args!("ignored a malformed frame ({} bytes of error)", why.len()));
                    }
                    Some(Err(err)) => {
                        log(format_args!("input closed: {}", stdio::kind_of(&err)));
                        break;
                    }
                    None => break,
                },
                _ = daemon.foreground_done(), if daemon.foreground.is_some() => daemon.foreground = None,
                () = output.closed() => {
                    log(format_args!("output closed"));
                    break;
                }
                _ = sweep.tick() => jobs::sweep_orphans(&daemon.supervisors),
            }
        }
        daemon.stop_all("the sandbox stopped").await;
        jobs::sweep_orphans(&daemon.supervisors);
        0
    }

    /// The proxy variables for what runs on when the network's policy changes (a service, a
    /// language server): given even while the network is off, when the port closes every
    /// connection, since a running program can't be given them later.
    fn lasting_env(forwarder: Option<&Forwarder>, ca_env: &[(String, String)]) -> Vec<(String, String)> {
        let mut env = if forwarder.is_some() { network::env() } else { Vec::new() };
        env.extend(ca_env.iter().cloned());
        env
    }

    /// Builds a repo map on a thread of its own: the walk lists and reads files without a pause,
    /// and on a slow mount nothing else would be answered until it ends.
    async fn map(
        tree: impl repomap::Tree + 'static,
        budget: u32,
        exclude: Vec<String>,
        cache: repomap::Cache,
    ) -> Outcome {
        let runtime = tokio::runtime::Handle::current();
        let (tx, built) = oneshot::channel();
        let started = std::thread::Builder::new().name("repomap".into()).spawn(move || {
            let _ = tx.send(runtime.block_on(repomap::run(&tree, budget, &exclude, &cache)));
        });
        let why = match started {
            Ok(_) => match built.await {
                Ok(outcome) => return outcome,
                Err(_) => "its thread stopped".to_string(),
            },
            Err(err) => err.to_string(),
        };
        Outcome::Failed { message: format!("the repo map could not be built: {why}") }
    }

    /// Starts language servers as supervised jobs the agent can't see: the same rlimits,
    /// Landlock layer and network proxy as its commands, with a socket for stdin and stdout.
    struct DaemonSpawn {
        supervisors: Supervisors,
        rlimits: Rlimits,
        self_exe: String,
        confine: bool,
        env: Vec<(String, String)>,
    }

    /// A running language server: dropping it stops the job, and with it everything it started.
    struct ServerJob {
        stop: Option<oneshot::Sender<()>>,
        _task: JoinHandle<()>,
    }

    impl Drop for ServerJob {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
        }
    }

    fn quoted(part: &str) -> String {
        format!("'{}'", part.replace('\'', "'\\''"))
    }

    #[async_trait]
    impl Spawn for DaemonSpawn {
        fn installed(&self, program: &str) -> bool {
            on_path(program)
        }

        async fn spawn(&self, command: &[String]) -> Result<Transport, String> {
            let spec = Spec {
                command: format!("exec {}", command.iter().map(|part| quoted(part)).collect::<Vec<_>>().join(" ")),
                cwd: files::WORKSPACE.into(),
                limit: None,
                rlimits: self.rlimits,
                self_exe: self.self_exe.clone(),
                owner: "lsp".into(),
                env: self.env.clone(),
                confine: self.confine,
                pty: None,
            };
            let (io, socket) = oneshot::channel();
            let capture = Capture::Stdio { io: Some(io), stderr: Arc::new(Mutex::new(Tail::new(8 * 1024))) };
            let (stop, stopped) = oneshot::channel();
            let supervisors = self.supervisors.clone();
            let task = tokio::spawn(async move {
                let ran = jobs::run(spec, capture, &supervisors, stopped).await;
                log(format_args!("language server ended: {:?} ms={}", ran.end, ran.duration.as_millis()));
            });
            let socket = socket.await.map_err(|_| "the job did not start".to_string())?;
            socket.set_nonblocking(true).map_err(|err| err.to_string())?;
            let socket = tokio::net::UnixStream::from_std(socket).map_err(|err| err.to_string())?;
            let (reader, writer) = socket.into_split();
            let job = ServerJob { stop: Some(stop), _task: task };
            Ok(Transport { reader: Box::new(reader), writer: Box::new(writer), guard: Box::new(job) })
        }
    }

    /// Reads the files the language servers are given, confined to the workspace.
    struct DaemonFiles {
        root: Arc<OwnedFd>,
        read_cap: u64,
    }

    #[async_trait]
    impl Files for DaemonFiles {
        async fn read(&self, path: &str) -> Result<String, String> {
            match files::read(&self.root, path, self.read_cap) {
                Outcome::File { content, .. } => Ok(content),
                Outcome::Failed { message } => Err(message),
                _ => Err("the file could not be read".into()),
            }
        }
    }

    /// The files of one repo map, until its caller goes away: then there is nothing more to find,
    /// so the walk ends.
    struct MapFiles {
        files: DaemonFiles,
        stop: Arc<AtomicBool>,
    }

    #[async_trait]
    impl repomap::Tree for MapFiles {
        async fn list(&self, dir: &str) -> Option<Vec<breacher_contracts::DirEntry>> {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            match files::list(&self.files.root, if dir.is_empty() { "." } else { dir }) {
                Outcome::Listing { entries } => Some(entries),
                _ => None,
            }
        }

        async fn read(&self, path: &str) -> Option<String> {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            self.files.read(path).await.ok()
        }
    }

    struct Daemon {
        out: mpsc::UnboundedSender<FromDaemon>,
        limits: Limits,
        root: Arc<OwnedFd>,
        /// The language servers, started when first asked.
        lsp: Arc<Lsp>,
        repo_map: repomap::Cache,
        /// The maps being built, by request, each with what makes it stop.
        maps: std::collections::HashMap<u64, Arc<AtomicBool>>,
        self_exe: String,
        supervisors: Supervisors,
        background: Table,
        /// `127.0.0.1:3128`, if it could be bound.
        forwarder: Option<Forwarder>,
        /// The raw tubes open inside the sandbox (Stage 19, #22).
        tubes: Tubes,
        /// The CA trust variables for the intercepting proxy (Stage 19, #22), empty if none.
        ca_env: Vec<(String, String)>,
        /// The agent's foreground command, if one is running.
        foreground: Option<Foreground>,
        /// Whether the agent's commands get their own Landlock layer (the daemon's is enforced).
        confine: bool,
        /// The user's terminal, if open (D-066). Not one of the agent's jobs.
        terminal: Option<Terminal>,
        /// The open services, by the client's id (D-147). Not the agent's jobs either.
        services: std::collections::HashMap<u64, DaemonService>,
    }

    struct Foreground {
        request: u64,
        /// Taken once the command has been asked to stop.
        stop: Option<oneshot::Sender<()>>,
        task: JoinHandle<()>,
    }

    impl Daemon {
        /// The proxy variables (while the network is on) and the intercept CA variables (always, if
        /// a CA was injected).
        fn network_env(&self) -> Vec<(String, String)> {
            let mut env =
                if self.forwarder.as_ref().is_some_and(Forwarder::is_on) { network::env() } else { Vec::new() };
            env.extend(self.ca_env.iter().cloned());
            env
        }

        fn reply(&self, id: u64, reply: Reply) {
            let _ = self.out.send(FromDaemon::Reply { id, reply });
        }

        fn outcome(&self, id: u64, outcome: Outcome) {
            self.reply(id, Reply::Outcome { outcome, truncated: false });
        }

        async fn foreground_done(&mut self) {
            if let Some(fg) = self.foreground.as_mut() {
                let _ = (&mut fg.task).await;
            }
        }

        fn cancel(&mut self, id: u64) {
            if let Some(stop) = self.maps.remove(&id) {
                stop.store(true, Ordering::Relaxed);
            }
            if let Some(fg) = self.foreground.as_mut().filter(|fg| fg.request == id) {
                if let Some(stop) = fg.stop.take() {
                    let _ = stop.send(());
                }
            }
        }

        /// Stops the foreground command, every background job and the terminal (saying `why`),
        /// and waits for them to end.
        async fn stop_all(&mut self, why: &str) {
            // Target tubes close on reset (Stage 19, #22): they are not the agent's jobs.
            self.tubes.stop_all();
            if let Some(open) = self.terminal.take() {
                open.close(why).await;
            }
            if let Some(mut fg) = self.foreground.take() {
                if let Some(stop) = fg.stop.take() {
                    let _ = stop.send(());
                }
                let _ = fg.task.await;
            }
            for job in self.background.stop_all() {
                job.wait().await;
            }
            let services: Vec<DaemonService> = self.services.drain().map(|(_, open)| open).collect();
            for open in services {
                open.close(why).await;
            }
            self.lsp.stop().await;
        }

        async fn handle(&mut self, id: u64, op: Op) {
            match op {
                Op::Ping => self.reply(id, Reply::Done),
                Op::Network { on } => match &self.forwarder {
                    Some(forwarder) => {
                        forwarder.set(on);
                        log(format_args!("network on={on}"));
                        self.reply(id, Reply::Done);
                    }
                    None if !on => self.reply(id, Reply::Done),
                    None => {
                        let message =
                            format!("the sandbox couldn't listen on {} for the network proxy", network::PROXY);
                        self.reply(id, Reply::Error { message });
                    }
                },
                Op::Reset => {
                    self.stop_all("the sandbox was reset").await;
                    log(format_args!("reset id={id}"));
                    self.reply(id, Reply::Done);
                }
                Op::Action { action } => self.act(id, action).await,
                Op::TubeOpen { tube, host, port } => match self.tubes.open(tube, host, port).await {
                    Ok(local) => {
                        log(format_args!("tube {tube} opened on 127.0.0.1:{local}"));
                        self.reply(id, Reply::Port { port: local });
                    }
                    Err(err) => self.reply(id, Reply::Error { message: format!("the tube couldn't open: {err}") }),
                },
                Op::TubeClose { tube } => {
                    self.tubes.close(tube);
                    self.reply(id, Reply::Done);
                }
                Op::TerminalOpen { terminal, size } => self.open_terminal(id, terminal, size),
                Op::TerminalInput { terminal, data } => match self.live_terminal(terminal) {
                    // Answered by the terminal once written.
                    Some(open) => {
                        if open.write(id, data).is_err() {
                            self.reply(id, Reply::Error { message: "the terminal has ended".into() });
                        }
                    }
                    None => self.reply(id, Reply::Error { message: "the terminal has ended".into() }),
                },
                Op::TerminalResize { terminal, size } => {
                    let reply = match self.live_terminal(terminal).map(|open| open.resize(size)) {
                        Some(Ok(())) => Reply::Done,
                        Some(Err(message)) => Reply::Error { message },
                        None => Reply::Error { message: "the terminal has ended".into() },
                    };
                    self.reply(id, reply);
                }
                Op::TerminalClose { terminal } => match self.terminal.take_if(|open| open.id == terminal) {
                    // Answered once its whole tree is gone.
                    Some(open) => {
                        let out = self.out.clone();
                        tokio::spawn(async move {
                            open.close("it was closed").await;
                            let _ = out.send(FromDaemon::Reply { id, reply: Reply::Done });
                        });
                    }
                    None => self.reply(id, Reply::Done),
                },
                Op::ServiceOpen { service, spec } => self.open_service(id, service, spec).await,
                Op::ServiceInput { service, data } => match self.live_service(service) {
                    // Answered by the service once written.
                    Some(open) => {
                        if open.write(id, data).is_err() {
                            self.reply(id, Reply::Error { message: "the service has ended".into() });
                        }
                    }
                    None => self.reply(id, Reply::Error { message: "the service has ended".into() }),
                },
                Op::ServiceClose { service } => match self.services.remove(&service) {
                    // Answered once its whole tree is gone.
                    Some(open) => {
                        let out = self.out.clone();
                        tokio::spawn(async move {
                            open.close("it was closed").await;
                            let _ = out.send(FromDaemon::Reply { id, reply: Reply::Done });
                        });
                    }
                    None => self.reply(id, Reply::Done),
                },
            }
        }

        /// The terminal with the client's id `terminal`, if it is still running.
        fn live_terminal(&self, terminal: u64) -> Option<&Terminal> {
            self.terminal.as_ref().filter(|open| open.id == terminal && !open.is_finished())
        }

        /// Opens the user's terminal: one at a time.
        fn open_terminal(&mut self, id: u64, terminal: u64, size: TerminalSize) {
            // Without the agent's own Landlock layer, its commands could open the terminal.
            if !self.confine {
                let message = "no terminal without Landlock: the agent's commands couldn't be kept away from it".into();
                return self.reply(id, Reply::Error { message });
            }
            if self.terminal.as_ref().is_some_and(|open| !open.is_finished()) {
                return self.reply(id, Reply::Error { message: "a terminal is already open".into() });
            }
            // Its CPU time isn't limited to a foreground command's.
            let mut rlimits = self.limits.rlimits;
            rlimits.cpu_secs = rlimits.cpu_secs.max(self.limits.background_max_timeout_ms / 1000);
            let setup = terminal::Setup { self_exe: self.self_exe.clone(), rlimits, env: self.network_env() };
            match Terminal::open(terminal, size, setup, &self.supervisors, &self.out) {
                Ok(open) => {
                    log(format_args!("terminal {terminal} opened"));
                    self.terminal = Some(open);
                    self.reply(id, Reply::Done);
                }
                Err(message) => {
                    self.reply(id, Reply::Error { message: format!("the terminal couldn't open: {message}") })
                }
            }
        }

        /// The service with the client's id `service`, if it is still running.
        fn live_service(&self, service: u64) -> Option<&DaemonService> {
            self.services.get(&service).filter(|open| !open.is_finished())
        }

        /// Opens a service: a program under its own supervisor, several at once (D-147).
        /// Only the client can ask: no command of the agent's can reach this protocol, and
        /// the service itself is confined like a language server, so the agent's jobs and
        /// the service are in separate Landlock domains.
        async fn open_service(&mut self, id: u64, service: u64, spec: ServiceSpec) {
            if !self.confine {
                let message = "no service without Landlock: the agent's commands couldn't be kept away from it".into();
                return self.reply(id, Reply::Error { message });
            }
            if let Err(why) = spec.validate() {
                let message = format!("the service can't start: {why}");
                return self.reply(id, Reply::Error { message });
            }
            if self.services.len() >= MAX_SERVICES {
                return self.reply(id, Reply::Error { message: "too many services are running".into() });
            }
            let mut env = lasting_env(self.forwarder.as_ref(), &self.ca_env);
            env.extend(spec.env.iter().cloned());
            let mut command = vec![spec.program];
            command.extend(spec.args.iter().cloned());
            // Its CPU time isn't limited to a foreground command's.
            let mut rlimits = self.limits.rlimits;
            rlimits.cpu_secs = rlimits.cpu_secs.max(self.limits.background_max_timeout_ms / 1000);
            let setup = service::Setup { self_exe: self.self_exe.clone(), rlimits, env, confine: self.confine };
            match DaemonService::open(service, command, setup, &self.supervisors, &self.out).await {
                Ok(open) => {
                    log(format_args!("service {service} opened"));
                    self.services.insert(service, open);
                    self.reply(id, Reply::Done);
                }
                Err(message) => {
                    self.reply(id, Reply::Error { message: format!("the service couldn't start: {message}") })
                }
            }
        }

        async fn act(&mut self, id: u64, action: SandboxAction) {
            match action {
                SandboxAction::Exec { command, cwd, timeout_ms, background } => {
                    let dir = match files::working_dir(&self.root, cwd.as_deref()) {
                        Ok(dir) => dir,
                        Err(why) => {
                            return self.outcome(id, Outcome::Failed { message: format!("working directory: {why}") });
                        }
                    };
                    if background {
                        self.start_background(id, command, dir, timeout_ms);
                    } else {
                        self.start_foreground(id, command, dir, timeout_ms).await;
                    }
                }
                SandboxAction::Intercepted | SandboxAction::Replay { .. } => self.outcome(
                    id,
                    Outcome::Failed {
                        message: "the intercepting proxy is handled on the host, not the daemon".into(),
                    },
                ),
                SandboxAction::JobStatus { job } => self.outcome(id, self.background.answer(&job, None)),
                SandboxAction::JobOutput { job, tail_bytes } => {
                    self.outcome(id, self.background.answer(&job, Some(tail_bytes)));
                }
                SandboxAction::JobStop { job } => match self.background.find(&job) {
                    Some(job) => {
                        // Answered once it has ended, which may take a moment (a fork bomb).
                        job.stop();
                        let out = self.out.clone();
                        tokio::spawn(async move {
                            job.wait().await;
                            let outcome = Outcome::Text { content: job.status() };
                            let _ =
                                out.send(FromDaemon::Reply { id, reply: Reply::Outcome { outcome, truncated: false } });
                        });
                    }
                    None => self.outcome(id, no_such_job(&job)),
                },
                SandboxAction::ReadFile { path } => {
                    let outcome = files::read(&self.root, &path, self.limits.read_cap);
                    log(format_args!("read id={id} ok={}", !matches!(outcome, Outcome::Failed { .. })));
                    self.outcome(id, outcome);
                }
                SandboxAction::WriteFile { path, content } => {
                    let outcome = files::write(&self.root, &path, &content, self.limits.write_cap);
                    log(format_args!("write id={id} ok={}", !matches!(outcome, Outcome::Failed { .. })));
                    self.outcome(id, outcome);
                }
                SandboxAction::Patch { path, edits, expected_hash } => {
                    let outcome = files::patch(&self.root, &path, &edits, &expected_hash, self.limits.write_cap);
                    log(format_args!("patch id={id} ok={}", !matches!(outcome, Outcome::Failed { .. })));
                    self.outcome(id, outcome);
                }
                SandboxAction::ListDir { path } => {
                    let outcome = files::list(&self.root, &path);
                    log(format_args!("list id={id} ok={}", !matches!(outcome, Outcome::Failed { .. })));
                    self.outcome(id, outcome);
                }
                SandboxAction::RepoMap { budget, exclude } => {
                    let files = DaemonFiles { root: Arc::clone(&self.root), read_cap: self.limits.read_cap };
                    let stop = Arc::new(AtomicBool::new(false));
                    // The finished ones hold the last handle.
                    self.maps.retain(|_, stop| Arc::strong_count(stop) > 1);
                    self.maps.insert(id, Arc::clone(&stop));
                    let (out, cache) = (self.out.clone(), self.repo_map.clone());
                    tokio::spawn(async move {
                        let outcome = map(MapFiles { files, stop }, budget, exclude, cache).await;
                        log(format_args!("repomap id={id} ok={}", !matches!(outcome, Outcome::Failed { .. })));
                        let _ = out.send(FromDaemon::Reply { id, reply: Reply::Outcome { outcome, truncated: false } });
                    });
                }
                SandboxAction::Diagnostics { .. }
                | SandboxAction::Definition { .. }
                | SandboxAction::References { .. }
                | SandboxAction::Hover { .. } => {
                    let (lsp, out) = (Arc::clone(&self.lsp), self.out.clone());
                    let files = DaemonFiles { root: Arc::clone(&self.root), read_cap: self.limits.read_cap };
                    tokio::spawn(async move {
                        let (outcome, truncated) = lsp.run(&action, &files).await;
                        log(format_args!("lsp id={id} truncated={truncated}"));
                        let _ = out.send(FromDaemon::Reply { id, reply: Reply::Outcome { outcome, truncated } });
                    });
                }
            }
        }

        async fn start_foreground(&mut self, id: u64, command: String, cwd: String, timeout_ms: Option<u64>) {
            // A command being stopped (its caller went away) is about to end: let it, so the
            // caller's next command doesn't find the daemon busy.
            if let Some(fg) = self.foreground.take_if(|fg| fg.stop.is_none()) {
                let _ = fg.task.await;
            }
            // The last command's task ends right after sending its reply, and the main loop may
            // read the caller's next request before it notices: a finished task is no command.
            if self.foreground.as_ref().is_some_and(|fg| fg.task.is_finished()) {
                self.foreground = None;
            }
            if self.foreground.is_some() {
                return self.reply(id, Reply::Error { message: "busy: a command is running".into() });
            }
            let limits = &self.limits;
            let limit = timeout_ms.unwrap_or(limits.default_timeout_ms).min(limits.max_timeout_ms);
            let spec = Spec {
                command,
                cwd,
                limit: Some(Duration::from_millis(limit)),
                rlimits: limits.rlimits,
                self_exe: self.self_exe.clone(),
                owner: "fg".into(),
                env: self.network_env(),
                confine: self.confine,
                pty: None,
            };
            let capture = Capture::First { cap: limits.output_cap as usize };
            let (stop, stopped) = oneshot::channel();
            let (supervisors, out) = (self.supervisors.clone(), self.out.clone());
            let task = tokio::spawn(async move {
                let ran = jobs::run(spec, capture, &supervisors, stopped).await;
                let (what, reply) = match ran.end {
                    // All of it: a command is stopped as soon as it prints past the cap.
                    End::TimedOut => {
                        let (stdout, stderr) = (decode(&ran.stdout), decode(&ran.stderr));
                        ("timeout", Reply::Timeout { stdout, stderr, truncated: ran.truncated })
                    }
                    End::Stopped => ("cancelled", Reply::Cancelled),
                    End::Failed(message) => {
                        ("error", Reply::Outcome { outcome: Outcome::Failed { message }, truncated: false })
                    }
                    End::Exited(exit_code) => {
                        let outcome = Outcome::Exec {
                            exit_code,
                            stdout: String::from_utf8_lossy(&ran.stdout).into_owned(),
                            stderr: String::from_utf8_lossy(&ran.stderr).into_owned(),
                        };
                        ("done", Reply::Outcome { outcome, truncated: ran.truncated })
                    }
                };
                log(format_args!("exec id={id} {what} ms={} truncated={}", ran.duration.as_millis(), ran.truncated));
                let _ = out.send(FromDaemon::Reply { id, reply });
            });
            self.foreground = Some(Foreground { request: id, stop: Some(stop), task });
        }

        fn start_background(&mut self, id: u64, command: String, cwd: String, timeout_ms: Option<u64>) {
            let (job, handles) = match self.background.add() {
                Ok(added) => added,
                Err(message) => return self.outcome(id, Outcome::Failed { message }),
            };
            let limits = &self.limits;
            let limit =
                timeout_ms.unwrap_or(limits.background_default_timeout_ms).min(limits.background_max_timeout_ms);
            // A long build may use more CPU time than a foreground command is allowed.
            let mut rlimits = limits.rlimits;
            rlimits.cpu_secs = rlimits.cpu_secs.max(limits.background_max_timeout_ms / 1000);
            let spec = Spec {
                command,
                cwd,
                limit: Some(Duration::from_millis(limit)),
                rlimits,
                self_exe: self.self_exe.clone(),
                owner: job.id.to_string(),
                env: self.network_env(),
                confine: self.confine,
                pty: None,
            };
            let capture = Capture::Last { stdout: Arc::clone(&job.stdout), stderr: Arc::clone(&job.stderr) };
            // The reply goes out before the task runs (one thread, no await in between), so
            // `Started` always precedes the job's `JobFinished`.
            self.outcome(id, Outcome::Started { job: job.id.clone() });
            let (supervisors, out) = (self.supervisors.clone(), self.out.clone());
            tokio::spawn(async move {
                let ran = jobs::run(spec, capture, &supervisors, handles.stop).await;
                log(format_args!("job {} ended: {:?} ms={}", job.id, ran.end, ran.duration.as_millis()));
                let event = job.finish(handles.done, ran.end, ran.duration);
                let _ = out.send(FromDaemon::Event { event });
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use breacher_contracts::DirEntry;

        use super::*;

        /// 200 directories, each slow to list, as across a virtual machine's boundary.
        struct Slow;

        #[async_trait]
        impl repomap::Tree for Slow {
            async fn list(&self, dir: &str) -> Option<Vec<DirEntry>> {
                std::thread::sleep(Duration::from_millis(2));
                let dirs = if dir.is_empty() { 200 } else { 0 };
                Some((0..dirs).map(|n| DirEntry { name: format!("d{n}"), is_dir: true, size: None }).collect())
            }

            async fn read(&self, _: &str) -> Option<String> {
                None
            }
        }

        /// On the daemon's kind of runtime: one thread.
        #[tokio::test]
        async fn a_slow_repo_map_does_not_hold_up_the_daemon() {
            // Several short waits: one long one could end while the walk holds the thread.
            let ticks = async {
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                biased;
                () = ticks => {}
                outcome = map(Slow, 100, Vec::new(), repomap::Cache::default()) => {
                    panic!("nothing else ran until the map was built: {outcome:?}");
                }
            }
        }
    }
}
