//! The network proxy of one [`BwrapSandbox`](crate::bwrap::BwrapSandbox), on the host.
//!
//! The sandbox's network namespace has nothing but its own loopback, so a command can only
//! reach the network through this proxy. It listens on a Unix socket in a private directory
//! (mode 0700) that is bind-mounted read-only into the sandbox at `/run/breacher`; inside, the
//! daemon forwards `127.0.0.1:3128` to it, and commands get `HTTP_PROXY` and friends pointing
//! there. The daemon starts each connection with a line naming the job that made it.
//!
//! * HTTPS is `CONNECT host:port` only. The host is checked against the policy, resolved here,
//!   and the tunnel is opened only if the TLS ClientHello's server name is that host. Nothing
//!   is decrypted and no certificate is injected.
//! * Plain HTTP is absolute-form (`GET http://host/path`), sent on with `Connection: close`.
//! * Names are resolved on the host, and only public addresses are dialled: an allowed name that
//!   resolves to loopback, a private network, link-local, CGNAT or multicast is refused. IP
//!   literals need a rule naming that exact address.
//! * Every request, allowed or blocked, is logged as a [`NetRequest`]: in the foreground
//!   command's observation, and as a [`SandboxEvent::NetRequest`]. Under `Off` nothing is
//!   allowed and nothing is logged.
//!
//! The job a request is attributed to is what the daemon says. A command that connects to the
//! socket directly could claim another job: attribution is for the log, never for the policy.

mod http;
mod intercept;
mod rules;
mod tls;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore, broadcast};

use breacher_contracts::{
    HttpExchange, JobId, NetRequest, NetResult, NetworkPolicy, ReplayRequest, SandboxEvent, Scope, ScopeDecision,
    Timestamp,
};

use self::intercept::{Intercept, Prepend};
use self::rules::Host;
use self::tls::Hello;

/// The socket's file name in the proxy's directory.
const SOCKET: &str = "proxy.sock";
/// Connections handled at once; more wait.
const MAX_CONNECTIONS: usize = 256;
/// How long the daemon's preamble and the request head may take.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the TLS ClientHello may take once the tunnel is open.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long connecting upstream may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a client may keep sending after upstream has finished.
const AFTER_UPSTREAM: Duration = Duration::from_secs(5);
/// How long a connection stays open without a byte from upstream once the client's side has ended.
/// The client is most likely gone, but one that only closed its sending side looks the same and may
/// be waiting for a slow answer, so this is long.
const CLIENT_ENDED: Duration = if cfg!(test) { Duration::from_millis(500) } else { Duration::from_secs(120) };
/// How long a finished foreground command waits for its last requests to be logged.
const SETTLE: Duration = Duration::from_secs(1);

/// The proxy: its directory, its policy, and its listener once serving.
pub(crate) struct Proxy {
    /// The private directory holding the socket, or why there is none.
    dir: Result<PathBuf, String>,
    shared: Arc<Shared>,
    listener: Mutex<Option<std::os::unix::net::UnixListener>>,
    task: Mutex<Option<tokio::task::AbortHandle>>,
}

/// Who made a request, as the daemon says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    /// The agent's foreground command, by its number ([`Foreground::command`]).
    Foreground(u64),
    /// A background job (later, the terminal too).
    Job(JobId),
    /// The daemon couldn't tell.
    Unknown,
}

/// The foreground commands' requests. They are numbered, so a request left over from one command
/// neither delays the next nor is reported as its own.
#[derive(Default)]
struct Foreground {
    /// The number of the last command to start.
    command: u64,
    /// That command's requests, while it runs.
    requests: Option<Vec<NetRequest>>,
    /// That command's connections not yet logged.
    open: usize,
}

struct Shared {
    policy: RwLock<NetworkPolicy>,
    /// The engagement scope the proxy enforces on every target connection (Stage 19, #21);
    /// `None` for no scope, where the network policy alone decides. Read live, so
    /// [`Proxy::set_scope`] takes effect on the next connection.
    scope: RwLock<Option<Scope>>,
    /// Per-target token buckets for the scope's `rate_limit` (requests/sec per host).
    throttle: Mutex<HashMap<String, TokenBucket>>,
    /// The intercepting web proxy (Stage 19, #22): the CA, leaf cache and capture store. `None` if
    /// the CA couldn't be generated, where in-scope TLS tunnels end-to-end without capture.
    intercept: Option<Arc<Intercept>>,
    /// Names resolved without asking the system resolver (tests).
    hosts: HashMap<String, Vec<IpAddr>>,
    events: broadcast::Sender<SandboxEvent>,
    foreground: Mutex<Foreground>,
    settled: Notify,
    slots: Arc<Semaphore>,
    /// Where to dial instead (tests).
    #[cfg(test)]
    redirect: Mutex<HashMap<SocketAddr, SocketAddr>>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().ok().and_then(|mut task| task.take()) {
            task.abort();
        }
        if let Ok(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Proxy {
    /// A proxy with its socket in a new private directory under `base`. A proxy that can't bind
    /// keeps the reason; [`Proxy::usable`] reports it and the sandbox stays offline.
    pub(crate) fn new(
        base: &Path,
        hosts: HashMap<String, Vec<IpAddr>>,
        events: broadcast::Sender<SandboxEvent>,
    ) -> Self {
        let bound = bind(base);
        let (dir, listener) = match bound {
            Ok((dir, listener)) => (Ok(dir), Some(listener)),
            Err(why) => (Err(why), None),
        };
        let intercept = match Intercept::new() {
            Ok(intercept) => Some(Arc::new(intercept)),
            Err(why) => {
                tracing::warn!(target: "breacher_sandbox", "the intercepting proxy is off: {why}");
                None
            }
        };
        let shared = Arc::new(Shared {
            policy: RwLock::new(NetworkPolicy::Off),
            scope: RwLock::new(None),
            throttle: Mutex::new(HashMap::new()),
            intercept,
            hosts,
            events,
            foreground: Mutex::default(),
            settled: Notify::new(),
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            #[cfg(test)]
            redirect: Mutex::new(HashMap::new()),
        });
        Self { dir, shared, listener: Mutex::new(listener), task: Mutex::new(None) }
    }

    /// The directory to mount at `/run/breacher`, if the proxy could bind.
    pub(crate) fn dir(&self) -> Option<&Path> {
        self.dir.as_deref().ok()
    }

    /// Why the network can't be turned on, if it can't.
    pub(crate) fn usable(&self) -> Result<(), String> {
        self.dir.as_ref().map(|_| ()).map_err(|why| format!("the network proxy can't start: {why}"))
    }

    /// Starts accepting connections (once; needs a tokio runtime).
    pub(crate) fn serve(&self) -> Result<(), String> {
        let Some(listener) = self.listener.lock().ok().and_then(|mut l| l.take()) else { return Ok(()) };
        let listener =
            UnixListener::from_std(listener).map_err(|err| format!("the network proxy can't start: {err}"))?;
        let shared = Arc::clone(&self.shared);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { continue };
                let Ok(slot) = Arc::clone(&shared.slots).acquire_owned().await else { return };
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    shared.handle(stream).await;
                    drop(slot);
                });
            }
        });
        if let Ok(mut slot) = self.task.lock() {
            *slot = Some(task.abort_handle());
        }
        Ok(())
    }

    pub(crate) fn policy(&self) -> NetworkPolicy {
        self.shared.policy.read().map(|p| p.clone()).unwrap_or_default()
    }

    /// Takes effect for the next connection.
    pub(crate) fn set_policy(&self, policy: NetworkPolicy) {
        if let Ok(mut current) = self.shared.policy.write() {
            *current = policy;
        }
    }

    /// The engagement scope the proxy enforces, if any.
    #[cfg(test)]
    pub(crate) fn scope(&self) -> Option<Scope> {
        self.shared.scope.read().ok().and_then(|s| s.clone())
    }

    /// Sets the engagement scope (Stage 19, #21). Takes effect for the next connection; the
    /// per-target rate limiters are reset so a new scope's limit starts fresh.
    pub(crate) fn set_scope(&self, scope: Option<Scope>) {
        if let Ok(mut current) = self.shared.scope.write() {
            *current = scope;
        }
        if let Ok(mut buckets) = self.shared.throttle.lock() {
            buckets.clear();
        }
    }

    /// The CA certificate (PEM) to inject into the sandbox trust store so in-sandbox clients trust
    /// the intercepted TLS (Stage 19, #22); `None` when interception is off. The CA private key
    /// stays on the host and is never returned or written where the sandbox can read it.
    pub(crate) fn ca_pem(&self) -> Option<String> {
        self.shared.intercept.as_ref().map(|i| i.ca_pem().to_string())
    }

    /// The web exchanges the intercepting proxy has captured (Stage 19, #22), newest last.
    pub(crate) fn intercepted(&self) -> Vec<HttpExchange> {
        self.shared.intercept.as_ref().map(|i| i.captured()).unwrap_or_default()
    }

    /// Whether a raw tube to `host:port` is allowed: only an in-scope target (Stage 19, #22).
    pub(crate) fn tube_allowed(&self, host: &str, port: u16) -> Result<(), String> {
        self.shared.tube_allowed(host, port)
    }

    /// Re-sends a (possibly mutated) request through the intercepting proxy, scope-checked first
    /// (Stage 19, #22).
    pub(crate) async fn replay(&self, request: ReplayRequest) -> Result<HttpExchange, String> {
        self.shared.replay(request).await
    }

    /// Starts collecting the foreground command's requests.
    pub(crate) fn begin_foreground(&self) {
        let mut foreground = self.shared.foreground();
        let command = foreground.command + 1;
        *foreground = Foreground { command, requests: Some(Vec::new()), open: 0 };
    }

    /// The foreground command's requests, once its connections are logged (at most
    /// [`SETTLE`] after it ends).
    pub(crate) async fn end_foreground(&self) -> Vec<NetRequest> {
        let wait = async {
            loop {
                let settled = self.shared.settled.notified();
                if self.shared.foreground().open == 0 {
                    break;
                }
                settled.await;
            }
        };
        let _ = tokio::time::timeout(SETTLE, wait).await;
        self.shared.foreground().requests.take().unwrap_or_default()
    }

    #[cfg(test)]
    fn redirect(&self, from: SocketAddr, to: SocketAddr) {
        self.shared.redirect.lock().unwrap().insert(from, to);
    }
}

/// Makes the private directory and binds the socket in it.
fn bind(base: &Path) -> Result<(PathBuf, std::os::unix::net::UnixListener), String> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = base.join(format!("breacher-net-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    let listener = std::os::unix::net::UnixListener::bind(dir.join(SOCKET))
        .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
        .map_err(|err| format!("{}: {err}", dir.display()));
    match listener {
        Ok(listener) => Ok((dir, listener)),
        Err(why) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(why)
        }
    }
}

/// One request being handled, for its log line.
struct Request {
    owner: Owner,
    started: Instant,
    time: Timestamp,
    host: String,
    port: u16,
    method: Option<String>,
    url: Option<String>,
}

/// A per-target rate limiter (a token bucket, implemented as GCRA). It never rejects a request:
/// [`TokenBucket::reserve`] returns the instant a request may proceed, spacing requests so the
/// host sees at most `rate` per second, after an initial burst of up to `rate`.
struct TokenBucket {
    /// The minimum spacing between requests, `1 / rate`.
    interval: Duration,
    /// How far ahead of now the schedule may run: the burst allowance, `interval * (rate - 1)`.
    tolerance: Duration,
    /// The theoretical arrival time of the next conforming request.
    tat: Instant,
}

impl TokenBucket {
    /// A bucket for `rate` requests per second (`rate >= 1`), as of `now`.
    fn new(rate: u32, now: Instant) -> Self {
        let interval = Duration::from_secs_f64(1.0 / f64::from(rate.max(1)));
        Self { interval, tolerance: interval * (rate.max(1) - 1), tat: now }
    }

    /// Reserves one request and returns when it may proceed (never before `now`).
    fn reserve(&mut self, now: Instant) -> Instant {
        let tat = self.tat.max(now);
        let proceed = tat.checked_sub(self.tolerance).unwrap_or(now).max(now);
        self.tat = tat + self.interval;
        proceed
    }
}

impl Shared {
    fn foreground(&self) -> MutexGuard<'_, Foreground> {
        self.foreground.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn handle(self: Arc<Self>, mut client: UnixStream) {
        let Ok(Ok(Some((preamble, buf)))) = tokio::time::timeout(HEAD_TIMEOUT, read_preamble(&mut client)).await else {
            return;
        };
        match preamble {
            Preamble::Http(who) => {
                let owner = match who.as_deref() {
                    Some("fg") => {
                        // Counted from here so a finished foreground command waits for this line.
                        let mut foreground = self.foreground();
                        foreground.open += 1;
                        Owner::Foreground(foreground.command)
                    }
                    Some(job) => Owner::Job(JobId::new(job)),
                    None => Owner::Unknown,
                };
                self.serve_request(owner.clone(), client, buf).await;
                if let Owner::Foreground(command) = owner {
                    let mut foreground = self.foreground();
                    if foreground.command == command {
                        foreground.open -= 1;
                        self.settled.notify_waiters();
                    }
                }
            }
            // A raw tube (Stage 19, #22): not tied to a foreground command's settle, since it may
            // stay open interactively past the command that opened it.
            Preamble::Tube { who, host, port } => {
                let owner = match who.as_deref() {
                    Some("fg") => Owner::Foreground(self.foreground().command),
                    Some(job) => Owner::Job(JobId::new(job)),
                    None => Owner::Unknown,
                };
                self.tube(owner, host, port, client, buf).await;
            }
        }
    }

    /// A raw tube to an in-scope target: scope-check, resolve, connect, then splice raw bytes both
    /// ways (TLS, if any, stays end-to-end). Logged as a [`NetRequest`].
    async fn tube(&self, owner: Owner, host: String, port: u16, mut client: UnixStream, early: Vec<u8>) {
        let policy = self.policy.read().map(|p| p.clone()).unwrap_or_default();
        if policy == NetworkPolicy::Off {
            return;
        }
        let time = Timestamp(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
        let mut req = Request { owner, started: Instant::now(), time, host, port, method: None, url: None };
        let (_host, mut upstream, _in_scope) = match self.open(&policy, &mut req, None, true).await {
            Ok(opened) => opened,
            Err((_status, why)) => return self.log(req, 0, 0, NetResult::Blocked { reason: why }),
        };
        let mut up = 0u64;
        if !early.is_empty() {
            if upstream.write_all(&early).await.is_err() {
                return self.log(req, 0, 0, NetResult::Allowed);
            }
            up = early.len() as u64;
        }
        let (sent, down) = splice(&mut client, &mut upstream).await;
        self.log(req, up + sent, down, NetResult::Allowed);
    }

    async fn serve_request(&self, owner: Owner, mut client: UnixStream, mut buf: Vec<u8>) {
        let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client, &mut buf)).await {
            Ok(Ok(head)) => head,
            Ok(Err(why)) => return refuse(&mut client, 400, &why).await,
            Err(_) => return,
        };
        let policy = self.policy.read().map(|p| p.clone()).unwrap_or_default();
        if policy == NetworkPolicy::Off {
            // Nothing is logged under Off.
            return refuse(&mut client, 403, "the network is off in this session").await;
        }
        let body = buf.split_off(head.len);
        let time = Timestamp(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
        if head.method == "CONNECT" {
            let Some((host, port)) = http::authority(&head.target, None) else {
                return refuse(&mut client, 400, "CONNECT needs host:port").await;
            };
            let req = Request { owner, started: Instant::now(), time, host, port, method: None, url: None };
            self.tunnel(&policy, req, client, body).await;
        } else if let Some((host, port, path)) = http::absolute(&head.target) {
            let in_scope = self.decision(&host, port, Some(&path)) == Some(ScopeDecision::InScope);
            let req = Request {
                owner,
                started: Instant::now(),
                time,
                host,
                port,
                method: Some(head.method.clone()),
                url: Some(head.target.clone()),
            };
            // In-scope plain HTTP is intercepted and captured (Stage 19, #22); everything else is
            // forwarded as one request as before.
            if in_scope && self.intercept.is_some() {
                let raw = [buf.as_slice(), body.as_slice()].concat();
                self.forward_intercept(&policy, req, client, &path, raw).await;
            } else {
                self.forward(&policy, req, client, &head, &path, body).await;
            }
        } else {
            refuse(&mut client, 400, "this proxy takes CONNECT host:port, or an absolute http:// URL").await;
        }
    }

    /// CONNECT: check, resolve, connect, then the ClientHello's server name must be the host.
    async fn tunnel(&self, policy: &NetworkPolicy, mut req: Request, mut client: UnixStream, early: Vec<u8>) {
        // CONNECT carries no visible path, so the scope sees `None` (a `path_prefix` rule only
        // governs plain HTTP).
        let (host, mut upstream, in_scope) = match self.open(policy, &mut req, None, false).await {
            Ok(opened) => opened,
            Err((status, why)) => return self.block(&mut client, req, status, why).await,
        };
        if client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() {
            return;
        }
        let mut hello = early;
        let check = tokio::time::timeout(HELLO_TIMEOUT, async {
            loop {
                match tls::client_hello(&hello) {
                    Hello::Incomplete if hello.len() < tls::MAX_HELLO => {}
                    Hello::Incomplete => return Hello::NotTls,
                    decided => return decided,
                }
                let mut chunk = [0u8; 4096];
                match client.read(&mut chunk).await {
                    Ok(0) | Err(_) => return Hello::Incomplete,
                    Ok(n) => hello.extend_from_slice(&chunk[..n]),
                }
            }
        })
        .await;
        let refused = match (check, &host) {
            (Ok(Hello::Sni(name)), Host::Name(asked)) if name == *asked => None,
            (Ok(Hello::Sni(name)), _) => Some(format!("the TLS server name `{name}` doesn't match {}", req.host)),
            (Ok(Hello::NoSni), Host::Ip(_)) => None,
            (Ok(Hello::NoSni), Host::Name(_)) => Some("the TLS hello names no server".into()),
            (Ok(Hello::NotTls), _) => Some("a CONNECT tunnel must carry TLS".into()),
            // The client gave up before saying anything: nothing was sent anywhere.
            (Ok(Hello::Incomplete), _) | (Err(_), _) => return,
        };
        if let Some(why) = refused {
            // The 200 is already out: just close.
            return self.log(req, 0, 0, NetResult::Blocked { reason: why });
        }
        // An in-scope TLS target is intercepted and captured (Stage 19, #22); everything else
        // tunnels end-to-end, so no certificate of ours is ever presented for a host out of scope.
        if in_scope {
            if let Some(intercept) = self.intercept.clone() {
                let hostname = req.host.clone();
                let port = req.port;
                return match intercept.tls(client, upstream, &hostname, port, hello).await {
                    Ok(served) => {
                        req.method = Some(served.method);
                        req.url = Some(served.url);
                        self.log(req, served.bytes_up, served.bytes_down, NetResult::Allowed)
                    }
                    Err(why) => {
                        tracing::debug!(target: "breacher_sandbox", host = %hostname, "interception failed: {why}");
                        self.log(req, 0, 0, NetResult::Allowed)
                    }
                };
            }
        }
        if upstream.write_all(&hello).await.is_err() {
            return self.log(req, 0, 0, NetResult::Allowed);
        }
        let (up, down) = splice(&mut client, &mut upstream).await;
        self.log(req, hello.len() as u64 + up, down, NetResult::Allowed);
    }

    /// Plain HTTP: check, resolve, connect, then exactly one request: the head with `Host`
    /// written from the checked URL, and its one body. What the client sends after that body is
    /// only read to see its side end, and dropped, so a second request (for another host on the
    /// same address) never goes out.
    async fn forward(
        &self,
        policy: &NetworkPolicy,
        mut req: Request,
        mut client: UnixStream,
        head: &http::Head,
        path: &str,
        early: Vec<u8>,
    ) {
        let framing = match http::framing(head) {
            Ok(framing) => framing,
            Err(why) => {
                refuse(&mut client, 400, &why).await;
                return self.log(req, 0, 0, NetResult::Blocked { reason: why });
            }
        };
        let (host, upstream, _in_scope) = match self.open(policy, &mut req, Some(path), false).await {
            Ok(opened) => opened,
            Err((status, why)) => return self.block(&mut client, req, status, why).await,
        };
        let upstream_head = http::upstream_head(head, &host.shown(), req.port, path);
        let (mut client_read, mut client_write) = client.into_split();
        let (mut upstream_read, mut upstream_write) = upstream.into_split();
        if upstream_write.write_all(&upstream_head).await.is_err() {
            return self.log(req, 0, 0, NetResult::Allowed);
        }
        let (body, down) = (AtomicU64::new(0), AtomicU64::new(0));
        let send = async {
            // A broken body: nothing more is sent, and the connection ends.
            let Ok(sent) = http::forward_body(&mut client_read, &mut upstream_write, early, framing).await else {
                return;
            };
            body.store(sent, Ordering::Relaxed);
            let _ = tokio::io::copy(&mut client_read, &mut tokio::io::sink()).await;
            stalled(&down).await;
        };
        let receive = async {
            relay(&mut upstream_read, &mut client_write, &down).await;
            let _ = client_write.shutdown().await;
        };
        // The response is copied while the body is sent, so a client waiting for
        // `100 Continue` gets it. The server may also answer and close before all of it is sent.
        tokio::select! {
            () = send => {}
            () = receive => {}
        }
        let up = upstream_head.len() as u64 + body.into_inner();
        self.log(req, up, down.into_inner(), NetResult::Allowed);
    }

    /// In-scope plain HTTP, intercepted and captured (Stage 19, #22). `raw` is the request bytes the
    /// proxy has already read; they are replayed to the intercept engine, which reads the rest of the
    /// request, forwards it, reads the response, captures the exchange and relays it back.
    async fn forward_intercept(
        &self,
        policy: &NetworkPolicy,
        mut req: Request,
        mut client: UnixStream,
        path: &str,
        raw: Vec<u8>,
    ) {
        let Some(intercept) = self.intercept.clone() else {
            return self.log(req, 0, 0, NetResult::Allowed);
        };
        let (_host, upstream, _in_scope) = match self.open(policy, &mut req, Some(path), false).await {
            Ok(opened) => opened,
            Err((status, why)) => return self.block(&mut client, req, status, why).await,
        };
        let hostname = req.host.clone();
        let port = req.port;
        match intercept.plain(Prepend::new(raw, client), upstream, &hostname, port, path).await {
            Ok(served) => {
                req.method = Some(served.method);
                req.url = Some(served.url);
                self.log(req, served.bytes_up, served.bytes_down, NetResult::Allowed);
            }
            Err(why) => {
                tracing::debug!(target: "breacher_sandbox", host = %hostname, "interception failed: {why}");
                self.log(req, 0, 0, NetResult::Allowed);
            }
        }
    }

    /// Checks the scope and the policy, resolves, and connects to the first public address that
    /// answers. The error is an HTTP status and a reason; 403 means blocked.
    ///
    /// The scope decision rule (Stage 19, #21), for a connection to `host:port` (and `path`, for
    /// plain HTTP):
    /// * scope set and `OutOfScope` → hard DENY: an explicit exclusion wins, and is not overridable;
    /// * scope set and `InScope` → ALLOW, skipping the network policy, then throttle per target;
    /// * no scope set, or `Unlisted` → fall back to the network policy unchanged, so hosts a preset
    ///   allows (e.g. crates.io) still work and a truly unknown host stays denied unless the policy
    ///   allows it. (Overriding an `Unlisted` host is done elsewhere by updating the scope.)
    async fn open(
        &self,
        policy: &NetworkPolicy,
        req: &mut Request,
        path: Option<&str>,
        require_in_scope: bool,
    ) -> Result<(Host, TcpStream, bool), (u16, String)> {
        let host = Host::parse(&req.host).ok_or((400, format!("`{}` isn't a host", req.host)))?;
        req.host = host.shown();
        let scope = self.scope.read().ok().and_then(|s| s.clone());
        let decision = scope.as_ref().map(|s| s.decide(&req.host, req.port, path));
        let in_scope = decision == Some(ScopeDecision::InScope);
        match decision {
            Some(ScopeDecision::OutOfScope) => {
                tracing::info!(target: "breacher_sandbox", host = %req.host, port = req.port, "scope: out of scope, denied");
                return Err((403, format!("{} is out of scope for this engagement", req.host)));
            }
            Some(ScopeDecision::InScope) => {
                tracing::debug!(target: "breacher_sandbox", host = %req.host, port = req.port, "scope: in scope, allowed");
            }
            other => {
                // A raw tube or SOCKS connection is for a target, so it is in-scope only (#22): an
                // unlisted (or no-scope) host is refused rather than deferred to the network policy,
                // unlike the HTTP proxy, which also carries dependency fetches.
                if require_in_scope {
                    return Err((403, format!("{} is not in scope for this engagement", req.host)));
                }
                if other == Some(ScopeDecision::Unlisted) {
                    tracing::debug!(target: "breacher_sandbox", host = %req.host, port = req.port, "scope: unlisted, deferring to the network policy");
                }
                rules::decide(policy, &host, req.port).map_err(|why| (403, why))?;
            }
        }
        // Throttle allowed traffic to in-scope targets to the program's rate limit (never a refusal).
        if decision == Some(ScopeDecision::InScope) {
            if let Some(rate) = scope.as_ref().and_then(|s| s.rate_limit) {
                self.throttle(&req.host, rate).await;
            }
        }
        let addrs = self.resolve(&host, req.port).await.map_err(|why| (502, why))?;
        let public: Vec<SocketAddr> = addrs.iter().copied().filter(|addr| rules::is_public(addr.ip())).collect();
        if public.is_empty() {
            let shown: Vec<String> = addrs.iter().map(|addr| addr.ip().to_string()).collect();
            return Err((403, format!("{} resolves to {}, a local or private address", req.host, shown.join(", "))));
        }
        let mut last = String::new();
        for addr in public {
            let dial = self.dial_address(addr);
            match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(dial)).await {
                Ok(Ok(stream)) => return Ok((host, stream, in_scope)),
                Ok(Err(err)) => last = err.to_string(),
                Err(_) => last = "timed out".into(),
            }
        }
        Err((502, format!("couldn't connect to {}: {last}", req.host)))
    }

    /// The scope decision for `host:port` (and `path`), or `None` when no scope is set.
    fn decision(&self, host: &str, port: u16, path: Option<&str>) -> Option<ScopeDecision> {
        let scope = self.scope.read().ok().and_then(|s| s.clone())?;
        Some(scope.decide(host, port, path))
    }

    /// Whether a raw tube to `host:port` is allowed: only an in-scope target (Stage 19, #22).
    /// Out-of-scope, unlisted and no-scope all refuse, with the reason.
    fn tube_allowed(&self, host: &str, port: u16) -> Result<(), String> {
        let shown = Host::parse(host).ok_or_else(|| format!("`{host}` isn't a host"))?.shown();
        match self.decision(&shown, port, None) {
            Some(ScopeDecision::InScope) => Ok(()),
            Some(ScopeDecision::OutOfScope) => Err(format!("{shown} is out of scope for this engagement")),
            Some(ScopeDecision::Unlisted) => {
                Err(format!("{shown} is not in the engagement scope; a tube needs an in-scope target"))
            }
            None => Err("no engagement scope is set; a tube needs an in-scope target".into()),
        }
    }

    /// Re-sends a (possibly mutated) request through the intercepting proxy (Stage 19, #22). The URL
    /// host is scope-checked (in-scope only) and throttled like any target connection; the exchange
    /// is captured and returned.
    async fn replay(&self, request: ReplayRequest) -> Result<HttpExchange, String> {
        let Some(intercept) = self.intercept.as_ref() else { return Err("the intercepting proxy is off".into()) };
        if self.policy.read().map(|p| p.clone()).unwrap_or_default() == NetworkPolicy::Off {
            return Err("the network is off in this session".into());
        }
        let (tls, host, port, path) = split_url(&request.url)?;
        let shown = Host::parse(&host).ok_or_else(|| format!("`{host}` isn't a host"))?.shown();
        let scope = self.scope.read().ok().and_then(|s| s.clone());
        match scope.as_ref().map(|s| s.decide(&shown, port, Some(&path))) {
            Some(ScopeDecision::InScope) => {}
            Some(ScopeDecision::OutOfScope) => return Err(format!("{shown} is out of scope for this engagement")),
            _ => return Err(format!("{shown} is not in the engagement scope")),
        }
        if let Some(rate) = scope.as_ref().and_then(|s| s.rate_limit) {
            self.throttle(&shown, rate).await;
        }
        let parsed = Host::parse(&shown).ok_or_else(|| format!("`{shown}` isn't a host"))?;
        let addrs = self.resolve(&parsed, port).await?;
        let addr = addrs
            .into_iter()
            .find(|a| rules::is_public(a.ip()))
            .ok_or_else(|| format!("{shown} resolves to a local or private address"))?;
        let started = Instant::now();
        let time = Timestamp(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
        let exchange = intercept
            .replay(intercept::Outbound {
                method: &request.method,
                host: &shown,
                port,
                path: &path,
                tls,
                headers: &request.headers,
                body: &request.body,
                addr,
            })
            .await?;
        let entry = NetRequest {
            time,
            job: None,
            host: shown,
            port,
            method: Some(request.method),
            url: Some(request.url),
            bytes_up: request.body.len() as u64,
            bytes_down: exchange.response_body.len() as u64,
            duration_ms: started.elapsed().as_millis() as u64,
            result: NetResult::Allowed,
        };
        let _ = self.events.send(SandboxEvent::NetRequest(entry));
        Ok(exchange)
    }

    /// Delays an in-scope request so each target host stays within `rate` requests per second,
    /// over a per-host token bucket. A rate of 0 means no limit. Never refuses, only waits.
    async fn throttle(&self, host: &str, rate: u32) {
        if rate == 0 {
            return;
        }
        let proceed = {
            let mut buckets = self.throttle.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            buckets.entry(host.to_string()).or_insert_with(|| TokenBucket::new(rate, now)).reserve(now)
        };
        let wait = proceed.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    async fn resolve(&self, host: &Host, port: u16) -> Result<Vec<SocketAddr>, String> {
        match host {
            Host::Ip(ip) => Ok(vec![SocketAddr::new(*ip, port)]),
            Host::Name(name) => {
                if let Some(ips) = self.hosts.get(name) {
                    return Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect());
                }
                let found = tokio::net::lookup_host((name.as_str(), port))
                    .await
                    .map_err(|err| format!("couldn't resolve {name}: {err}"))?;
                Ok(found.collect())
            }
        }
    }

    #[cfg(not(test))]
    fn dial_address(&self, addr: SocketAddr) -> SocketAddr {
        addr
    }

    #[cfg(test)]
    fn dial_address(&self, addr: SocketAddr) -> SocketAddr {
        self.redirect.lock().unwrap().get(&addr).copied().unwrap_or(addr)
    }

    /// Answers with `status` and logs the request: as blocked for a 403, as allowed (it failed
    /// upstream) otherwise.
    async fn block(&self, client: &mut UnixStream, req: Request, status: u16, why: String) {
        refuse(client, status, &why).await;
        let result = if status == 403 { NetResult::Blocked { reason: why } } else { NetResult::Allowed };
        self.log(req, 0, 0, result);
    }

    fn log(&self, req: Request, bytes_up: u64, bytes_down: u64, result: NetResult) {
        let job = match &req.owner {
            Owner::Job(job) => Some(job.clone()),
            Owner::Foreground(_) | Owner::Unknown => None,
        };
        let entry = NetRequest {
            time: req.time,
            job,
            host: req.host,
            port: req.port,
            method: req.method,
            url: req.url,
            bytes_up,
            bytes_down,
            duration_ms: req.started.elapsed().as_millis() as u64,
            result,
        };
        if let Owner::Foreground(command) = req.owner {
            let mut foreground = self.foreground();
            if foreground.command == command {
                if let Some(requests) = &mut foreground.requests {
                    requests.push(entry.clone());
                }
            }
        }
        let _ = self.events.send(SandboxEvent::NetRequest(entry));
    }
}

/// What the daemon's first line said this connection is.
enum Preamble {
    /// `job <who>`: an HTTP(S) proxy connection. `who` is `fg`, a job id, or `None` (`-`).
    Http(Option<String>),
    /// `tube <who> <host> <port>`: a raw tube to a target (Stage 19, #22).
    Tube { who: Option<String>, host: String, port: u16 },
}

/// The daemon's first line. `job <who>` is an HTTP proxy connection (`fg` for the foreground
/// command, `-` when it couldn't tell, else a job id); `tube <who> <host> <port>` is a raw tube.
/// Returns the parsed preamble and whatever followed the line.
async fn read_preamble(stream: &mut UnixStream) -> std::io::Result<Option<(Preamble, Vec<u8>)>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    while !buf.contains(&b'\n') {
        if buf.len() > 256 {
            return Ok(None);
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let end = buf.iter().position(|b| *b == b'\n').unwrap_or(0);
    let line = String::from_utf8_lossy(&buf[..end]).into_owned();
    let rest = buf.split_off(end + 1);
    let who = |w: &str| (w != "-").then(|| w.to_string());
    let mut parts = line.split(' ');
    let preamble = match parts.next() {
        Some("job") => Preamble::Http(parts.next().and_then(who)),
        Some("tube") => {
            let (Some(w), Some(host), Some(port), None) = (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Ok(None);
            };
            let Ok(port) = port.parse::<u16>() else { return Ok(None) };
            Preamble::Tube { who: who(w), host: host.to_string(), port }
        }
        _ => return Ok(None),
    };
    Ok(Some((preamble, rest)))
}

/// Splits a full `http://` or `https://` URL into (tls, host, port, path). Credentials in the URL
/// and any other scheme are refused.
fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (tls, rest, default) = if let Some(r) = url.strip_prefix("https://").or_else(|| url.strip_prefix("HTTPS://")) {
        (true, r, 443u16)
    } else if let Some(r) = url.strip_prefix("http://").or_else(|| url.strip_prefix("HTTP://")) {
        (false, r, 80u16)
    } else {
        return Err(format!("`{url}` must be an http:// or https:// URL"));
    };
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        return Err("a URL with credentials isn't allowed".into());
    }
    let (host, port) = http::authority(authority, Some(default)).ok_or_else(|| format!("`{url}` has no host"))?;
    let path = if path.starts_with(['?', '#']) { format!("/{path}") } else { path.to_string() };
    Ok((tls, host, port, path))
}

async fn read_head(stream: &mut UnixStream, buf: &mut Vec<u8>) -> Result<http::Head, String> {
    loop {
        if let Some(head) = http::head(buf)? {
            return Ok(head);
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err("the request ended early".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

async fn refuse(stream: &mut UnixStream, status: u16, why: &str) {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Bad Gateway",
    };
    let body = format!("blocked by Breacher: {why}\n");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Copies `from` to `to` until either ends, adding up the bytes in `moved` as they go.
async fn relay(from: &mut (impl AsyncRead + Unpin), to: &mut (impl AsyncWrite + Unpin), moved: &AtomicU64) {
    let mut chunk = vec![0; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut chunk).await {
        if to.write_all(&chunk[..n]).await.is_err() {
            return;
        }
        moved.fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// Returns once `moved` has stood still for [`CLIENT_ENDED`].
async fn stalled(moved: &AtomicU64) {
    loop {
        let before = moved.load(Ordering::Relaxed);
        tokio::time::sleep(CLIENT_ENDED).await;
        if moved.load(Ordering::Relaxed) == before {
            return;
        }
    }
}

/// Copies both ways; returns (client → upstream, upstream → client). Once upstream is done,
/// the client gets [`AFTER_UPSTREAM`] to finish too, so a client that never closes its side
/// can't keep the connection (and its log line) open forever; once the client is done, upstream
/// may go on for as long as it sends something every [`CLIENT_ENDED`].
async fn splice<A, B>(client: &mut A, upstream: &mut B) -> (u64, u64)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let (sent, received) = (AtomicU64::new(0), AtomicU64::new(0));
    let up = async {
        relay(&mut client_read, &mut upstream_write, &sent).await;
        let _ = upstream_write.shutdown().await;
    };
    let down = async {
        relay(&mut upstream_read, &mut client_write, &received).await;
        let _ = client_write.shutdown().await;
    };
    tokio::pin!(up, down);
    tokio::select! {
        () = &mut up => tokio::select! {
            () = &mut down => {}
            () = stalled(&received) => {}
        },
        () = &mut down => {
            let _ = tokio::time::timeout(AFTER_UPSTREAM, up).await;
        }
    }
    (sent.load(Ordering::Relaxed), received.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests;
