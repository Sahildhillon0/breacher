//! The [`Sandbox`] contract: executes actions in isolation.

use async_trait::async_trait;
use futures_core::stream::BoxStream;
use serde::{Deserialize, Serialize};

use crate::{
    ActionId, CheckpointId, JobId, NetworkAccess, NetworkPolicy, Observation, OpenService, OpenTerminal, SandboxAction,
    SandboxActionKind, SandboxError, ServiceSpec, TerminalSize, Timestamp, ToolId, WorkspaceDiff,
};

/// What a sandbox backend can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    /// Backend name, e.g. `bubblewrap`, `fake`.
    pub backend: String,
    /// Whether execution is actually isolated from the host. The TUI shows this prominently.
    pub isolated: bool,
    /// What commands can reach on the network: the policy the sandbox enforces, or
    /// unrestricted for a backend without one, which is to be read together with `isolated`.
    pub network: NetworkAccess,
    /// Whether background jobs are supported: `Exec { background: true }`, the `Job*` actions
    /// and [`SandboxEvent::JobFinished`].
    #[serde(default)]
    pub jobs: bool,
    /// Whether [`Sandbox::open_terminal`] works: the user's interactive terminal (`ctrl+t`).
    #[serde(default)]
    pub terminal: bool,
    /// Whether [`Sandbox::checkpoint`], [`Sandbox::restore`] and [`Sandbox::diff`] work: undo.
    #[serde(default)]
    pub checkpoints: bool,
    /// Whether the backend runs language servers: [`SandboxActionKind::LSP`] are all listed, or
    /// none is. Whether there is a server for this project is told by each action's answer.
    #[serde(default)]
    pub lsp: bool,
    /// Whether [`Sandbox::start_service`] works: a long-lived program spoken to over a byte
    /// stream, run where commands run (a user-added MCP server, D-147).
    #[serde(default)]
    pub services: bool,
    /// The offensive tools commands can run here (Stage 18, #20). Empty when the backend provides
    /// none, which says nothing about what happens to be installed.
    #[serde(default)]
    pub toolkit: Vec<ToolId>,
    /// Supported action kinds.
    pub actions: Vec<SandboxActionKind>,
}

/// What [`Sandbox::protect`] covers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Protection {
    /// How the paths are kept.
    pub how: ProtectionKind,
    /// The workspace-relative paths kept read-only (what existed when the rules were given).
    pub kept: Vec<String>,
    /// Rules that matched nothing then: only the controller's gate holds those.
    pub unmatched: Vec<String>,
    /// What the backend couldn't cover, in words for the user (a protected file with another
    /// hard link in the workspace, too many paths).
    pub gaps: Vec<String>,
}

/// How a backend keeps protected paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionKind {
    /// Nothing is kept; the gate is the only enforcement.
    #[default]
    None,
    /// File actions (`WriteFile`, `Patch`) to them fail, symlinks followed; commands can still
    /// change them.
    FileActions,
    /// They are mounted read-only: no command or file action can change them.
    ReadOnlyMounts,
}

/// Executes [`SandboxAction`]s in isolation and returns [`Observation`]s.
///
/// Contract:
/// * an unsupported action kind returns [`SandboxError::Unsupported`];
/// * action-level failures (non-zero exit, missing file, path outside the workspace) are
///   [`Observation`]s, not errors;
/// * a foreground command that hits its time limit is stopped, and answers with what it had
///   printed ([`Observation::timed_out`]) when the backend still has it, else
///   [`SandboxError::Timeout`];
/// * a path that escapes the workspace never succeeds;
/// * the returned observation's `action_id` equals the given `id`;
/// * an isolated backend that supports `Exec` really runs the command;
/// * [`reset`](Sandbox::reset) keeps the workspace;
/// * dropping an in-flight `execute` future cancels the action, and the next call still works;
/// * the sandbox enforces its own limits regardless of what the controller allowed.
///
/// Background jobs, when [`SandboxCapabilities::jobs`] is set:
/// * `Exec { background: true }` returns [`Outcome::Started`](crate::Outcome::Started) at once,
///   with a job id no other job of this sandbox has had;
/// * every started job ends with exactly one [`SandboxEvent::JobFinished`] for its id, carrying
///   the shell's exit code when it exited by itself;
/// * the `Job*` actions on an id the sandbox never started don't succeed;
/// * [`reset`](Sandbox::reset) stops every job the agent started.
///
/// Without jobs, `Exec { background: true }` returns [`SandboxError::Unsupported`], the `Job*`
/// kinds aren't listed, and [`subscribe`](Sandbox::subscribe) returns an empty stream.
///
/// The network, when [`SandboxCapabilities::network`] is [`NetworkAccess::Controlled`]:
/// * it starts [`NetworkPolicy::Off`];
/// * [`set_network`](Sandbox::set_network) takes effect for the next connection, and
///   `capabilities().network` reports it at once;
/// * the requests a command makes are in its observation's `network`, and every request is
///   also a [`SandboxEvent::NetRequest`] (except under `Off`, where nothing is logged);
/// * local and private addresses are never reachable through it, whatever the policy.
///
/// A backend that has no control over the network reports [`NetworkAccess::Unrestricted`], and
/// `set_network` returns [`SandboxError::Unsupported`].
///
/// The user's terminal, when [`SandboxCapabilities::terminal`] is set:
/// * [`open_terminal`](Sandbox::open_terminal) starts a shell in the same place as commands,
///   with a terminal of the given size; one at a time is enough (a second may be refused);
/// * the shell echoes input, and sees each resize (`stty size`);
/// * it is not a job of the agent's: it isn't in the job table, sends no `JobFinished`, and
///   outlives the agent's commands, foreground and background;
/// * [`Terminal::close`](crate::Terminal::close), dropping the handle, and [`reset`](Sandbox::reset)
///   end it and everything it started, and its events then end with
///   [`TerminalEvent::Closed`](crate::TerminalEvent::Closed); a closed terminal's `write` and
///   `resize` fail.
///
/// Without a terminal, `open_terminal` returns [`SandboxError::Unsupported`] with the reason.
///
/// Services, when [`SandboxCapabilities::services`] is set:
/// * [`start_service`](Sandbox::start_service) runs the program where commands run (inside
///   the sandbox when isolated), in the workspace root, with the backend's scrubbed base
///   environment under the spec's own;
/// * several services may run at once; a service is not a job of the agent's: it isn't in
///   the job table, sends no `JobFinished`, and outlives the agent's commands;
/// * [`Service::close`](crate::Service::close), dropping the handle, and [`reset`](Sandbox::reset)
///   end it and everything it started, and its events then end with
///   [`ServiceEvent::Closed`](crate::ServiceEvent::Closed) carrying the tail of its stderr
///   when it stopped on its own; a closed service's `write` fails.
///
/// Without services, `start_service` returns [`SandboxError::Unsupported`] with the reason.
///
/// Files: a `ReadFile` answers [`Outcome::File`](crate::Outcome::File), with the hash a
/// [`SandboxAction::Patch`] sends back (the lowercase hex SHA-256 of the file's raw bytes).
/// Patches, when [`SandboxActionKind::Patch`] is listed, follow [`SandboxAction::Patch`].
///
/// Language servers, when [`SandboxCapabilities::lsp`] is set:
/// * [`SandboxActionKind::LSP`] are all listed; they are read-only, never change a file, and
///   answer with [`Outcome::Diagnostics`](crate::Outcome::Diagnostics),
///   [`Outcome::Locations`](crate::Outcome::Locations) or
///   [`Outcome::Hover`](crate::Outcome::Hover), positions as in [`Position`](crate::Position);
/// * the server runs where commands run (inside the sandbox when isolated), is started on first
///   need and kept until [`reset`](Sandbox::reset) or the sandbox ends;
/// * what the server sees is the files as they are on disk when the action is called;
/// * a path outside the workspace, a line or column of 0, or a `Diagnostics` with no paths is
///   an [`Outcome::Failed`](crate::Outcome::Failed); a file with no server to ask (its type is
///   not handled, the server isn't installed, the project lacks what it needs) is an
///   [`Outcome::NoLanguageServer`](crate::Outcome::NoLanguageServer) saying why;
/// * every request has a time limit: a server that doesn't answer in time is a `Failed` saying
///   so, and diagnostics that hadn't settled come back with `settled: false`.
///
/// Without it, [`SandboxActionKind::LSP`] aren't listed and `execute` returns
/// [`SandboxError::Unsupported`] with the reason.
///
/// The repo map, when [`SandboxActionKind::RepoMap`] is listed:
/// * [`SandboxAction::RepoMap`] is read-only, never changes a file, and answers
///   [`Outcome::Text`](crate::Outcome::Text);
/// * a `budget` of 0 is an [`Outcome::Failed`](crate::Outcome::Failed);
/// * the answer never takes more than `budget` tokens, counted as four bytes to a token, and is
///   cut between lines, never inside one;
/// * it outlines at least Rust source files (`.rs`), and any other languages the backend knows;
/// * the same workspace and the same arguments give the same answer;
/// * a file matching `exclude` is never read, let alone named, and neither is anything outside
///   the workspace, such as the target of a symbolic link;
/// * it names only what is in the workspace, by workspace-relative paths with `/`.
///
/// Checkpoints, when [`SandboxCapabilities::checkpoints`] is set:
/// * [`checkpoint`](Sandbox::checkpoint) records the workspace as it is now (files, their
///   contents and permission bits, directories, symbolic links as links, never followed),
///   except what the backend leaves out ([`WorkspaceDiff::not_covered`]), and returns its id;
///   when nothing changed since the last one it may return that one's id;
/// * [`diff`](Sandbox::diff) says what changed from one checkpoint to another, or to now;
/// * [`restore`](Sandbox::restore) puts the workspace back as it was at a checkpoint: contents,
///   deleted files and directories, permission bits, and removes what was created since; it
///   returns what it undid (the diff from the checkpoint to how things were just before), and
///   never writes outside the workspace or through a symbolic link;
/// * any checkpoint can be restored, an older one after a newer one too, and checkpoints
///   survive [`reset`](Sandbox::reset);
/// * an id this sandbox never returned, or whose store is gone, is
///   [`SandboxError::NoCheckpoint`]; a checkpoint that would pass the store's size cap is
///   [`SandboxError::LimitExceeded`], and nothing is recorded.
///
/// Without checkpoints, all three return [`SandboxError::Unsupported`].
#[async_trait]
pub trait Sandbox: Send + Sync {
    /// What this backend supports.
    fn capabilities(&self) -> SandboxCapabilities;

    /// Executes one action.
    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError>;

    /// Checks the backend is usable.
    async fn health(&self) -> Result<(), SandboxError>;

    /// Kills anything running and returns to a clean state (the workspace is kept).
    async fn reset(&self) -> Result<(), SandboxError>;

    /// Sets the network policy, for the next connection a command makes. The default, for
    /// backends that can't restrict the network, is [`SandboxError::Unsupported`].
    async fn set_network(&self, policy: NetworkPolicy) -> Result<(), SandboxError> {
        let _ = policy;
        Err(SandboxError::Unsupported("this sandbox can't restrict the network".into()))
    }

    /// Sets the engagement scope the sandbox enforces on every target connection (Stage 19, #21),
    /// for the next connection a command makes; `None` for no scope, where the network policy alone
    /// decides. Only a backend with a network proxy enforces it; the default, for backends that
    /// can't restrict the network, is to do nothing.
    fn set_scope(&self, scope: Option<crate::Scope>) {
        let _ = scope;
    }

    /// Opens a raw tube to an in-scope target (Stage 19, #22): a `127.0.0.1` port inside the sandbox
    /// that forwards to `target`, so `nc`/pwntools reach it. Checked against the scope (#21) before
    /// it opens and logged. The default, for backends without target tubes, is
    /// [`SandboxError::Unsupported`].
    async fn open_tube(&self, target: crate::TubeTarget) -> Result<crate::TubeInfo, SandboxError> {
        let _ = target;
        Err(SandboxError::Unsupported("this sandbox has no target tubes".into()))
    }

    /// The port of the scope-checked SOCKS proxy inside the sandbox (#22), for tools driven through
    /// proxychains; `None` for a backend without one.
    fn socks_port(&self) -> Option<u16> {
        None
    }

    /// The web exchanges the intercepting proxy has captured (#22), newest last. The default, for
    /// backends without one, is none.
    async fn intercepted(&self) -> Result<Vec<crate::HttpExchange>, SandboxError> {
        Ok(Vec::new())
    }

    /// Re-sends a (possibly mutated) request through the intercepting proxy (#22), checked against
    /// the scope first. The default, for backends without one, is [`SandboxError::Unsupported`].
    async fn replay(&self, request: crate::ReplayRequest) -> Result<crate::HttpExchange, SandboxError> {
        let _ = request;
        Err(SandboxError::Unsupported("this sandbox has no intercepting proxy".into()))
    }

    /// Opens the user's interactive terminal (`ctrl+t`) with `size`. The default, for backends
    /// without one, is [`SandboxError::Unsupported`].
    async fn open_terminal(&self, size: TerminalSize) -> Result<OpenTerminal, SandboxError> {
        let _ = size;
        Err(SandboxError::Unsupported("this sandbox has no terminal".into()))
    }

    /// Starts a long-lived program (a service) in the workspace root, spoken to over a byte
    /// stream. The default, for backends without services, is [`SandboxError::Unsupported`].
    async fn start_service(&self, spec: ServiceSpec) -> Result<OpenService, SandboxError> {
        let _ = spec;
        Err(SandboxError::Unsupported("this sandbox can't start a service".into()))
    }

    /// Records the workspace as it is now. The default, for backends without checkpoints, is
    /// [`SandboxError::Unsupported`].
    async fn checkpoint(&self) -> Result<CheckpointId, SandboxError> {
        Err(SandboxError::Unsupported("this sandbox has no checkpoints".into()))
    }

    /// Puts the workspace back as it was at `checkpoint`, and says what that undid.
    async fn restore(&self, checkpoint: &CheckpointId) -> Result<WorkspaceDiff, SandboxError> {
        let _ = checkpoint;
        Err(SandboxError::Unsupported("this sandbox has no checkpoints".into()))
    }

    /// What changed from `from` to `to`, or to now when `to` is `None`.
    async fn diff(&self, from: &CheckpointId, to: Option<&CheckpointId>) -> Result<WorkspaceDiff, SandboxError> {
        let _ = (from, to);
        Err(SandboxError::Unsupported("this sandbox has no checkpoints".into()))
    }

    /// Keeps the paths the path globs `rules` match ([`ProjectPolicy::protect`](crate::ProjectPolicy),
    /// workspace-relative) from being changed by anything run in the sandbox, as far as the
    /// backend can, replacing any rules given before, and says what that covers. A backend that
    /// must restart to apply them ends its jobs and the user's terminal, as
    /// [`reset`](Sandbox::reset) does. Restoring a checkpoint leaves protected paths as they are.
    /// The default, for backends that can't protect anything, is [`SandboxError::Unsupported`]:
    /// the controller's gate is then the only enforcement.
    async fn protect(&self, rules: Vec<String>) -> Result<Protection, SandboxError> {
        let _ = rules;
        Err(SandboxError::Unsupported("this sandbox can't keep paths read-only".into()))
    }

    /// The sandbox's events from now on. Dropping the stream unsubscribes. The default, for
    /// backends without jobs, is an empty stream.
    fn subscribe(&self) -> BoxStream<'static, SandboxEvent> {
        Box::pin(Empty)
    }
}

/// Something that happened in a sandbox outside any one `execute` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SandboxEvent {
    /// A background job ended: it exited, hit its time limit, or was stopped.
    JobFinished {
        /// The job.
        job: JobId,
        /// The shell's exit code; `None` when it was killed (time limit, stop, reset, signal).
        exit_code: Option<i32>,
        /// How long it ran.
        duration_ms: u64,
        /// Whether output was dropped (only the last part of each stream is kept).
        truncated: bool,
        /// How it ended, in the sandbox's words, the same the job actions answer with, e.g.
        /// "job j1 exited with code 0 after 3.1 s" or "job j1 was lost: the sandbox stopped".
        #[serde(default)]
        status: String,
    },
    /// A command made a network request through the sandbox's proxy.
    NetRequest(NetRequest),
}

/// One network request, as the sandbox's proxy saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetRequest {
    /// When it was made.
    pub time: Timestamp,
    /// The job that made it, when the sandbox can tell.
    pub job: Option<JobId>,
    /// The host asked for.
    pub host: String,
    /// The port asked for.
    pub port: u16,
    /// The HTTP method (plain HTTP only; HTTPS is a tunnel the proxy can't see into).
    pub method: Option<String>,
    /// The full URL (plain HTTP only).
    pub url: Option<String>,
    /// Bytes sent by the command.
    pub bytes_up: u64,
    /// Bytes received by the command.
    pub bytes_down: u64,
    /// How long the connection lasted.
    pub duration_ms: u64,
    /// Whether it was let through.
    pub result: NetResult,
}

/// Whether the proxy let a request through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum NetResult {
    /// Let through.
    Allowed,
    /// Refused.
    Blocked {
        /// Why, in words the agent and the user can act on.
        reason: String,
    },
}

/// The stream of a backend without events.
struct Empty;

impl futures_core::Stream for Empty {
    type Item = SandboxEvent;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(None)
    }
}
