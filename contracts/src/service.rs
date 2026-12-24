//! A long-lived program a sandbox runs for its caller, spoken to over a byte stream: the
//! sandbox's side of a user-added MCP server (Stage 12, D-147), and the same shape the
//! language servers already run behind.
//!
//! A service is not the agent's: what is written to it isn't approved one action at a time
//! (its caller is trusted code that already went through the gate for the work it asks the
//! service to do), it isn't a job (no `JobFinished`, no job id the agent could guess), and it
//! ends on [`Service::close`], on dropping the handle, on [`Sandbox::reset`](crate::Sandbox::reset)
//! or when the sandbox ends. It runs where the agent's commands run — inside the sandbox when
//! the backend is isolated — with the backend's own scrubbed environment underneath
//! [`ServiceSpec::env`]: a service in a sandbox never sees the host's environment (its
//! variables, proxy secrets and the like), only its own.

use async_trait::async_trait;
use futures_core::stream::BoxStream;
use serde::{Deserialize, Serialize};

use crate::SandboxError;

/// What to run as a service: a program and its arguments, in the workspace root, with extra
/// environment variables (a configured MCP server's credentials, resolved through `accounts`
/// by the caller).
///
/// The program is looked up the way the backend looks up commands (on its `PATH`, which
/// inside a sandbox is the sandbox's own), or run as given when it contains a path. It is
/// never a shell command line: arguments are arguments.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// The program to run.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Environment variables added to (and overriding) the backend's base environment, as
    /// `(name, value)` pairs. A value may hold a credential the caller resolved: it is for
    /// the program only, and must never be logged.
    pub env: Vec<(String, String)>,
}

impl std::fmt::Debug for ServiceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Values are redacted whatever they hold.
        let names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("ServiceSpec")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &names)
            .finish()
    }
}

impl ServiceSpec {
    /// Whether the spec can be run at all, and why not, in words that name no value.
    pub fn validate(&self) -> Result<(), String> {
        if self.program.trim().is_empty() {
            return Err("the program is empty".into());
        }
        if self.program.contains('\0') || self.args.iter().any(|arg| arg.contains('\0')) {
            return Err("the program or an argument contains a zero byte".into());
        }
        for (name, value) in &self.env {
            if name.is_empty() || name.contains('=') || name.chars().any(|c| c.is_control()) {
                return Err("an environment variable has no usable name".into());
            }
            if value.contains('\0') {
                return Err(format!("the environment variable `{name}` contains a zero byte"));
            }
        }
        Ok(())
    }
}

/// What an open service sends, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceEvent {
    /// Bytes the program wrote on its standard output.
    Output(Vec<u8>),
    /// The service has ended (the program exited, it was closed, the sandbox was reset or
    /// stopped). Nothing follows it. The reason is in words for the caller, with the tail of
    /// the program's stderr when it said why it stopped.
    Closed {
        /// Why it ended, e.g. "the service exited with code 0" or "the sandbox was reset".
        reason: String,
    },
}

/// A running service. Dropping it closes the service, like [`Service::close`] but without
/// waiting.
#[async_trait]
pub trait Service: Send + Sync {
    /// Sends bytes to the program's standard input. Returns once the service has taken them;
    /// an error once it has ended.
    async fn write(&self, bytes: &[u8]) -> Result<(), SandboxError>;

    /// Ends the program and everything it started, and returns once they are gone. Closing a
    /// service that has already ended does nothing.
    async fn close(&self) -> Result<(), SandboxError>;
}

/// An open service: its input, and the stream of what it sends.
pub struct OpenService {
    /// Write and close. Dropping it closes the service.
    pub service: Box<dyn Service>,
    /// The program's output, then one [`ServiceEvent::Closed`], then the end of the stream. A
    /// backend may stop reading the program's output while this isn't read (the program then
    /// waits), but never drops any of it.
    pub events: BoxStream<'static, ServiceEvent>,
}

impl std::fmt::Debug for OpenService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenService").finish_non_exhaustive()
    }
}
