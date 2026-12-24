//! A service (D-147): a supervised program with a socket for its stdin and stdout, as a
//! language server has, but owned by the client rather than by one of the daemon's tables.
//!
//! The daemon starts it under a supervisor like any job: the same rlimits, cgroup scope,
//! Landlock layer and process-tree tracking, so closing it kills exactly its tree. It is
//! not one of the agent's jobs: it has no time limit or output cap, isn't in the job table,
//! sends no `JobFinished`, and only close, a reset or the daemon ending stop it. Several
//! may run at once.
//!
//! Output is read from the socket at most [`WINDOW`] bytes ahead of the client's
//! acknowledgements; past that the reader waits, the socket's buffer fills, and the
//! program's writes block. Nothing is dropped and nothing piles up in memory.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::job::{End, Tail};
use crate::jobs::{self, Capture, Ran, Spec, Supervisors};
use crate::protocol::{FromDaemon, Reply};

/// Bytes of output sent ahead of the client's acknowledgements.
const WINDOW: usize = 64 * 1024;
/// The most output read from the socket at once.
const CHUNK: u32 = 16 * 1024;
/// How long the output still in the socket may take to be sent once the program is gone.
const DRAIN: Duration = Duration::from_secs(2);

/// What the daemon passes on to a service it opens.
pub(crate) struct Setup {
    /// This binary, to run as the supervisor.
    pub self_exe: String,
    /// The rlimits of every process in the service.
    pub rlimits: crate::protocol::Rlimits,
    /// The environment beyond the daemon's own: the network proxy's variables and the
    /// service's own, as the client gave them.
    pub env: Vec<(String, String)>,
    /// Add the agent's Landlock layer, as for a language server.
    pub confine: bool,
}

/// An open service.
pub(crate) struct Service {
    /// Input to write, with the request to answer once written.
    input: mpsc::UnboundedSender<(u64, Vec<u8>)>,
    /// Output bytes the daemon may still send ahead of the client.
    credit: Arc<Semaphore>,
    stop: Option<oneshot::Sender<()>>,
    /// Why it was stopped, for [`FromDaemon::ServiceClosed`].
    why: Arc<Mutex<Option<String>>>,
    /// Ends once `ServiceClosed` has been sent.
    task: JoinHandle<()>,
}

fn quoted(part: &str) -> String {
    format!("'{}'", part.replace('\'', "'\\''"))
}

/// The program's stderr, as one line, for the closed reason.
fn said(tail: &Mutex<Tail>) -> String {
    let Ok(tail) = tail.lock() else { return String::new() };
    let text = tail.last(2_000);
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect()
}

impl Service {
    /// Opens a service running `command` (a program and its arguments) in `/workspace`.
    pub(crate) async fn open(
        id: u64,
        command: Vec<String>,
        setup: Setup,
        supervisors: &Supervisors,
        out: &mpsc::UnboundedSender<FromDaemon>,
    ) -> Result<Self, String> {
        let stderr = Arc::new(Mutex::new(Tail::new(8 * 1024)));
        let spec = Spec {
            command: format!("exec {}", command.iter().map(|part| quoted(part)).collect::<Vec<_>>().join(" ")),
            cwd: "/workspace".into(),
            limit: None,
            rlimits: setup.rlimits,
            self_exe: setup.self_exe,
            owner: format!("service-{id}"),
            env: setup.env,
            confine: setup.confine,
            pty: None,
        };
        let (io, socket) = oneshot::channel();
        let capture = Capture::Stdio { io: Some(io), stderr: Arc::clone(&stderr) };
        let (stop, stopped) = oneshot::channel();
        let (ran_tx, ran_rx) = oneshot::channel::<Ran>();
        let supervisors = supervisors.clone();
        tokio::spawn(async move {
            let ran = jobs::run(spec, capture, &supervisors, stopped).await;
            let _ = ran_tx.send(ran);
        });
        let socket = socket.await.map_err(|_| "the job did not start".to_string())?;
        socket.set_nonblocking(true).map_err(|err| err.to_string())?;
        let socket = tokio::net::UnixStream::from_std(socket).map_err(|err| err.to_string())?;
        let (mut reader, writer) = socket.into_split();

        let credit = Arc::new(Semaphore::new(WINDOW));
        let (input, inbox) = mpsc::unbounded_channel();
        let why = Arc::new(Mutex::new(None));
        let (ended_tx, ended) = watch::channel(false);
        let reader_task = {
            let credit = Arc::clone(&credit);
            let out = out.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; CHUNK as usize];
                loop {
                    let Ok(permit) = credit.acquire_many(CHUNK).await else { return };
                    permit.forget();
                    match reader.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            credit.add_permits((CHUNK as usize) - n);
                            if out.send(FromDaemon::ServiceOutput { service: id, data: buf[..n].to_vec() }).is_err() {
                                return;
                            }
                        }
                    }
                }
            })
        };
        let writer_task = tokio::spawn(write_input(writer, inbox, out.clone(), ended.clone()));
        let (task_why, out_task, said_tail) = (Arc::clone(&why), out.clone(), Arc::clone(&stderr));
        let task = tokio::spawn(async move {
            let ran = ran_rx.await.unwrap_or_else(|_| Ran {
                end: End::Failed("the job task was lost".into()),
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
                duration: Duration::ZERO,
            });
            let _ = ended_tx.send(true);
            let reader_abort = reader_task.abort_handle();
            if tokio::time::timeout(DRAIN, reader_task).await.is_err() {
                reader_abort.abort();
            }
            let _ = writer_task.await;
            let reason = match ran.end {
                End::Exited(Some(0)) => "the service exited".to_string(),
                End::Exited(Some(code)) => format!("the service exited with code {code}"),
                End::Exited(None) => "the service was killed".to_string(),
                End::Stopped => {
                    task_why.lock().ok().and_then(|mut why| why.take()).unwrap_or_else(|| "it was closed".into())
                }
                End::TimedOut => "it ran out of time".to_string(),
                End::Failed(why) => format!("the service couldn't start: {why}"),
            };
            let reason = match said(&said_tail) {
                tail if tail.is_empty() => reason,
                tail => format!("{reason} ({tail})"),
            };
            eprintln!("breacher-sandboxd: service {id} closed ms={}", ran.duration.as_millis());
            let _ = out_task.send(FromDaemon::ServiceClosed { service: id, reason });
        });
        Ok(Self { input, credit, stop: Some(stop), why, task })
    }

    /// Queues input; `request` is answered once it is written.
    pub(crate) fn write(&self, request: u64, data: Vec<u8>) -> Result<(), ()> {
        self.input.send((request, data)).map_err(|_| ())
    }

    /// The client consumed `bytes` of output (the client is the host: trusted to count right).
    pub(crate) fn acknowledge(&self, bytes: u32) {
        self.credit.add_permits(bytes as usize);
    }

    /// Whether it has ended.
    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Ends the program and its whole tree; `why` goes into `ServiceClosed`. Returns once
    /// that has been sent.
    pub(crate) async fn close(mut self, why: &str) {
        if let Ok(mut reason) = self.why.lock() {
            reason.get_or_insert_with(|| why.to_string());
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = self.task.await;
    }
}

/// Writes queued input to the socket and answers each request; once the service has ended,
/// answers what is left with an error.
async fn write_input(
    mut writer: tokio::net::unix::OwnedWriteHalf,
    mut inbox: mpsc::UnboundedReceiver<(u64, Vec<u8>)>,
    out: mpsc::UnboundedSender<FromDaemon>,
    mut ended: watch::Receiver<bool>,
) {
    let answer = |id: u64, reply: Reply| {
        let _ = out.send(FromDaemon::Reply { id, reply });
    };
    let gone = || Reply::Error { message: "the service has ended".into() };
    loop {
        let (id, data) = tokio::select! {
            next = inbox.recv() => match next {
                Some(next) => next,
                None => return,
            },
            _ = ended.wait_for(|ended| *ended) => break,
        };
        let written = tokio::select! {
            written = writer.write_all(&data) => written.map_err(|err| err.to_string()),
            _ = ended.wait_for(|ended| *ended) => Err("the service has ended".to_string()),
        };
        match written {
            Ok(()) => {
                let _ = writer.flush().await;
                answer(id, Reply::Done);
            }
            Err(message) => answer(id, Reply::Error { message }),
        }
    }
    inbox.close();
    while let Ok((id, _)) = inbox.try_recv() {
        answer(id, gone());
    }
}
