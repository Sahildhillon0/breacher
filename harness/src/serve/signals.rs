//! When the OS asks this process to end: a signal on Unix, a console event on Windows. Without a
//! listener either ends it on the spot, with the session not written back and, for the TUI, the
//! terminal left in raw mode.

use std::time::Duration;

use tokio::task::JoinHandle;

/// Why the engine is told to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// `breacher --stop`.
    Asked,
    /// The OS. Windows ends a process about five seconds after its console closed.
    ByOs,
}

/// Whose process it is, which decides what ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Who {
    /// The background service: ctrl+c in the terminal it was started in ends it, and on Unix that
    /// terminal closing doesn't (D-151).
    Service,
    /// A TUI in this terminal. Its ctrl+c is a key; once the terminal is given back it cuts short
    /// what quitting still waits for, as it always did, so it isn't listened for.
    Terminal,
}

/// How long the engine gets to end in good order: more than its own limits together.
const PATIENCE: Duration = Duration::from_secs(10);

/// Tells the engine through `stop` when the OS asks this process to end, counting from when `asked`
/// was made. An engine stuck in something that doesn't come back never hears it: the process ends at
/// the second asking, or after [`PATIENCE`].
pub(crate) fn end_engine(who: Who, mut asked: Asked, stop: impl Fn(Stop) + Send + 'static) -> JoinHandle<()> {
    tokio::spawn(async move {
        asked.next().await;
        tracing::info!("the system asked Breacher to end");
        stop(Stop::ByOs);
        let _ = tokio::time::timeout(PATIENCE, asked.next()).await;
        tracing::warn!("Breacher was cut off before it had ended in good order");
        if who == Who::Terminal {
            crate::tui::give_back_terminal();
        }
        std::process::exit(1);
    })
}

/// What the OS asks, from the moment it is made. Where it can't be listened for, the OS ends the
/// process as if nobody listened.
pub(crate) struct Asked(Option<Listening>);

impl Asked {
    pub(crate) fn listen(who: Who) -> Self {
        Self(Listening::new(who).inspect_err(|err| tracing::warn!(%err, "no signals are heard")).ok())
    }

    /// Returns once the OS asks this process to end.
    pub(crate) async fn next(&mut self) {
        match &mut self.0 {
            Some(listening) => listening.next().await,
            None => std::future::pending().await,
        }
    }
}

#[cfg(unix)]
struct Listening {
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    /// The service's only.
    interrupt: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl Listening {
    fn new(who: Who) -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            interrupt: if who == Who::Service { Some(signal(SignalKind::interrupt())?) } else { None },
        })
    }

    async fn next(&mut self) {
        let Self { terminate, hangup, interrupt } = self;
        match interrupt {
            Some(interrupt) => loop {
                tokio::select! {
                    _ = terminate.recv() => return,
                    _ = interrupt.recv() => return,
                    // The terminal the service was started from is gone; the service goes on.
                    _ = hangup.recv() => {}
                }
            },
            None => tokio::select! {
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            },
        }
    }
}

#[cfg(windows)]
struct Listening {
    close: tokio::signal::windows::CtrlClose,
    logoff: tokio::signal::windows::CtrlLogoff,
    shutdown: tokio::signal::windows::CtrlShutdown,
    /// Never a key, whatever mode the console is in.
    ctrl_break: tokio::signal::windows::CtrlBreak,
    /// The service's only.
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
}

#[cfg(windows)]
impl Listening {
    fn new(who: Who) -> std::io::Result<Self> {
        use tokio::signal::windows as console;
        Ok(Self {
            close: console::ctrl_close()?,
            logoff: console::ctrl_logoff()?,
            shutdown: console::ctrl_shutdown()?,
            ctrl_break: console::ctrl_break()?,
            ctrl_c: if who == Who::Service { Some(console::ctrl_c()?) } else { None },
        })
    }

    async fn next(&mut self) {
        let Self { close, logoff, shutdown, ctrl_break, ctrl_c } = self;
        let ctrl_c = async {
            match ctrl_c {
                Some(ctrl_c) => drop(ctrl_c.recv().await),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = close.recv() => {}
            _ = logoff.recv() => {}
            _ = shutdown.recv() => {}
            _ = ctrl_break.recv() => {}
            () = ctrl_c => {}
        }
    }
}
