//! A foreground command run as a process of this machine, from its start to its answer: shared by
//! This directory (`host.rs`) and the Windows sandbox (`windows.rs`), so both end a command and
//! show its output the same way.

use std::future::Future;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

use breacher_contracts::{ActionId, Observation, Outcome, SandboxError};

use crate::host::{DRAIN, LINGER};
use crate::job::{Tail, decode};

/// How much of each of stdout and stderr is kept.
pub(crate) const OUTPUT_CAP: usize = 64 * 1024;

/// What one stream has printed so far. It lives outside the future that reads the stream, so the
/// time limit, or a pipe that never closes, doesn't lose it.
struct Printed {
    /// The first bytes: what is shown of a command that ended by itself.
    first: Vec<u8>,
    /// The last bytes: what is shown of one stopped at its limit, since they say what it was at.
    last: Tail,
    total: usize,
}

impl Printed {
    fn new() -> Mutex<Self> {
        Mutex::new(Self { first: Vec::new(), last: Tail::new(OUTPUT_CAP), total: 0 })
    }

    fn push(&mut self, chunk: &[u8]) {
        let room = OUTPUT_CAP.saturating_sub(self.first.len()).min(chunk.len());
        self.first.extend_from_slice(&chunk[..room]);
        self.last.push(chunk);
        self.total += chunk.len();
    }

    fn cut(&self) -> bool {
        self.total > OUTPUT_CAP
    }

    /// The first [`OUTPUT_CAP`] bytes, and how many more there were.
    fn beginning(&self) -> String {
        if !self.cut() {
            return decode(&self.first);
        }
        // Never through a token (D-074).
        let kept = &self.first[..crate::cut::end(&self.first)];
        format!("{}\n… [{} more bytes not shown]", decode(kept), self.total - kept.len())
    }

    /// The last [`OUTPUT_CAP`] bytes, and how many came before them.
    fn ending(&self) -> String {
        let kept = self.last.last_bytes(OUTPUT_CAP);
        if !self.cut() {
            return decode(&kept);
        }
        format!("[{} earlier bytes not shown] …\n{}", self.total - kept.len(), decode(&kept))
    }
}

/// Reads a stream to its end into `printed`.
async fn read(mut stream: impl AsyncRead + Unpin, printed: &Mutex<Printed>) {
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut printed) = printed.lock() {
                    printed.push(&chunk[..n]);
                }
            }
        }
    }
}

/// Sees a started command to its end and answers for it. `exited` waits for its shell and gives
/// the exit code; `kill` ends the shell and everything it started, and is called once, whatever
/// happened: what the shell left behind gets [`LINGER`] to finish its output, so it can't keep the
/// command waiting. `limit` is the shell's; past it the answer is what had been printed, or
/// [`SandboxError::Timeout`] when that is nothing.
pub(crate) async fn attend(
    id: ActionId,
    limit: Duration,
    (stdout, stderr): (impl AsyncRead + Unpin, impl AsyncRead + Unpin),
    exited: impl Future<Output = io::Result<Option<i32>>>,
    kill: impl FnOnce(),
) -> Result<Observation, SandboxError> {
    let (out, err) = (Printed::new(), Printed::new());
    let reading = async {
        tokio::join!(read(stdout, &out), read(stderr, &err));
    };
    tokio::pin!(reading);
    let mut read_all = false;
    let status = tokio::time::timeout(limit, async {
        tokio::pin!(exited);
        tokio::select! {
            status = &mut exited => status,
            _ = &mut reading => {
                read_all = true;
                exited.await
            }
        }
    })
    .await;
    if !read_all && status.is_ok() {
        read_all = tokio::time::timeout(LINGER, &mut reading).await.is_ok();
    }
    kill();
    if !read_all {
        // The pipes close with the processes, unless one was handed to a process outside.
        let _ = tokio::time::timeout(DRAIN, &mut reading).await;
    }
    let broke = |_| SandboxError::Other("the command's output is unavailable".into());
    let (out, err) = (out.lock().map_err(broke)?, err.lock().map_err(broke)?);
    let mut observation = match status {
        Ok(status) => {
            let exit_code = status.map_err(|err| SandboxError::Other(format!("waiting for the command: {err}")))?;
            Observation::new(id, Outcome::Exec { exit_code, stdout: out.beginning(), stderr: err.beginning() })
        }
        Err(_) if out.total == 0 && err.total == 0 => return Err(SandboxError::Timeout),
        Err(_) => {
            let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
            Observation::timed_out(id, out.ending(), err.ending(), limit_ms)
        }
    };
    observation.truncated = out.cut() || err.cut();
    Ok(observation)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `attend` on a command that printed `stdout`, holds its pipe open when `held`, and
    /// exits at once with 0 or never.
    async fn ran(stdout: &str, held: bool, exits: bool) -> Result<Observation, SandboxError> {
        let (mut ours, theirs) = tokio::io::duplex(1024 * 1024);
        tokio::io::AsyncWriteExt::write_all(&mut ours, stdout.as_bytes()).await.unwrap();
        let ours = held.then_some(ours);
        let exited = async {
            if !exits {
                std::future::pending::<()>().await;
            }
            Ok(Some(0))
        };
        let mut killed = 0;
        // Killing closes the pipes, as ending the processes does.
        let kill = || {
            killed += 1;
            drop(ours);
        };
        let limit = Duration::from_millis(if exits { 30_000 } else { 300 });
        let observation = attend(ActionId::new("t"), limit, (theirs, tokio::io::empty()), exited, kill).await;
        assert_eq!(killed, 1, "what the command left behind is always ended");
        observation
    }

    #[tokio::test]
    async fn a_command_stopped_at_its_limit_answers_with_what_it_had_printed() {
        let observation = ran("compiling a\ncompiling b\n", true, false).await.expect("an answer");
        let Outcome::Exec { exit_code, stdout, .. } = &observation.outcome else { panic!("{observation:?}") };
        assert_eq!((*exit_code, stdout.as_str()), (None, "compiling a\ncompiling b\n"));
        assert!(observation.warnings.iter().any(|w| w.contains("time limit of 0.3 s")), "{observation:?}");
        assert!(!observation.truncated);
        assert_eq!(ran("", true, false).await.unwrap_err(), SandboxError::Timeout, "nothing to show");
    }

    #[tokio::test]
    async fn a_stopped_command_shows_the_end_of_a_long_output_and_a_finished_one_its_start() {
        let long: String = (0..20_000).map(|n| format!("line {n}\n")).collect();
        let stopped = ran(&long, true, false).await.expect("an answer");
        let Outcome::Exec { stdout, .. } = &stopped.outcome else { panic!("{stopped:?}") };
        let (note, kept) = stdout.split_once(" …\n").expect("a note on what was cut");
        assert!(kept.ends_with("line 19998\nline 19999\n") && kept.starts_with("line "), "{}", &kept[..40]);
        assert_eq!(note, format!("[{} earlier bytes not shown]", long.len() - kept.len()));
        assert!(stopped.truncated);

        let finished = ran(&long, false, true).await.expect("an answer");
        let Outcome::Exec { exit_code, stdout, .. } = &finished.outcome else { panic!("{finished:?}") };
        assert!(*exit_code == Some(0) && stdout.starts_with("line 0\nline 1\n"));
        assert!(stdout.ends_with(" more bytes not shown]") && finished.truncated);
    }

    #[tokio::test]
    async fn what_a_command_leaves_running_does_not_keep_it_waiting() {
        let started = std::time::Instant::now();
        let observation = ran("quick\n", true, true).await.expect("an answer");
        let Outcome::Exec { exit_code, stdout, .. } = observation.outcome else { panic!("expected exec") };
        assert_eq!((exit_code, stdout.as_str()), (Some(0), "quick\n"));
        assert!(started.elapsed() < Duration::from_secs(5), "it waited for its leftovers");
    }
}
