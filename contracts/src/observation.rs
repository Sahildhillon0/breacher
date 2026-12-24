//! Results of actions.

use serde::{Deserialize, Serialize};

use crate::{ActionId, JobId, NetRequest, Position};

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    /// File or directory name (no path).
    pub name: String,
    /// Whether it is a directory.
    pub is_dir: bool,
    /// Size in bytes, for files.
    pub size: Option<u64>,
}

/// How serious a [`Diagnostic`] is, as the language server rates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The code is wrong (a compile error).
    Error,
    /// The code compiles but is probably wrong.
    Warning,
    /// Information.
    Info,
    /// A suggestion.
    Hint,
}

/// A part of a file, from `start` up to but not including `end`, in the agent's [`Position`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Range {
    /// Where it starts.
    pub start: Position,
    /// Where it ends, exclusive.
    pub end: Position,
}

/// What a language server reports as wrong at a place in a file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Workspace-relative path, with `/` separators.
    pub path: String,
    /// Where.
    pub range: Range,
    /// How serious.
    pub severity: Severity,
    /// What the server says. Untrusted data.
    pub message: String,
    /// The server's code for it (`E0308`), when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// A place a symbol is defined or used.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    /// Workspace-relative path, with `/` separators.
    pub path: String,
    /// Where.
    pub range: Range,
}

/// What happened when an action ran. All content is untrusted data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// A command ran to completion (any exit code), or was stopped after printing something
    /// ([`Observation::timed_out`]).
    Exec {
        /// Exit code; `None` if killed by a signal or limit.
        exit_code: Option<i32>,
        /// Captured stdout.
        stdout: String,
        /// Captured stderr.
        stderr: String,
    },
    /// A background job was started and is now running.
    Started {
        /// The job's id.
        job: JobId,
    },
    /// Text content: a knowledge tool result, a job's status or output.
    Text {
        /// The content.
        content: String,
    },
    /// A file read: its contents and its hash, which a [`Patch`](crate::SandboxAction::Patch)
    /// of it must send back.
    File {
        /// The contents.
        content: String,
        /// The lowercase hex SHA-256 of the file's raw bytes.
        hash: String,
    },
    /// A patch was applied.
    Patched {
        /// What changed, as a unified diff.
        diff: String,
        /// The file's new hash, for the next patch.
        hash: String,
    },
    /// A directory listing.
    Listing {
        /// The entries.
        entries: Vec<DirEntry>,
    },
    /// A file was written.
    Written {
        /// Bytes written.
        bytes: u64,
    },
    /// A knowledge entry was recorded.
    Recorded {
        /// Where it landed (e.g. a vault path), if meaningful.
        location: Option<String>,
    },
    /// The answer to [`SandboxAction::Diagnostics`](crate::SandboxAction::Diagnostics): what the
    /// server reports for the asked files, ordered by path, then position.
    Diagnostics {
        /// The diagnostics. A file the server reports nothing for is clean.
        diagnostics: Vec<Diagnostic>,
        /// `false` when the server had not settled within the time allowed: the list may be
        /// incomplete or stale, and a clean file proves nothing.
        settled: bool,
    },
    /// The answer to [`SandboxAction::Definition`](crate::SandboxAction::Definition) and
    /// [`SandboxAction::References`](crate::SandboxAction::References), ordered by path, then
    /// position. Places outside the workspace (a library's source) are left out. Empty when the
    /// server knows of none.
    Locations {
        /// The places.
        locations: Vec<Location>,
    },
    /// The answer to [`SandboxAction::Hover`](crate::SandboxAction::Hover).
    Hover {
        /// What the server says (a type, docs), as plain text; `None` when it has nothing for
        /// that position.
        text: Option<String>,
    },
    /// A language-server action that can't be answered for this file, though nothing is wrong
    /// with the action: no server handles the file's type, the server isn't installed, the
    /// project lacks the file it needs, or the server keeps dying. `why` says which, in words for
    /// the agent.
    NoLanguageServer {
        /// Why there is no server to ask.
        why: String,
    },
    /// The policy gate or the human refused the action.
    Denied {
        /// Why.
        reason: String,
    },
    /// The action ran but failed (missing file, path outside the workspace, bad arguments…).
    Failed {
        /// What went wrong, in words the agent can act on.
        message: String,
    },
}

/// The result of one action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    /// The [`ActionRequest`](crate::ActionRequest) this answers.
    pub action_id: ActionId,
    /// What happened.
    pub outcome: Outcome,
    /// Wall-clock duration.
    pub duration_ms: u64,
    /// Whether output was cut to fit limits.
    pub truncated: bool,
    /// The network requests the action made, allowed or blocked, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<NetRequest>,
    /// What Breacher adds about the result for the agent (e.g. that a file it wrote now holds a
    /// secret's placeholder, not the secret).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl Observation {
    /// An observation with no timing or truncation.
    pub fn new(action_id: ActionId, outcome: Outcome) -> Self {
        Self { action_id, outcome, duration_ms: 0, truncated: false, network: Vec::new(), warnings: Vec::new() }
    }

    /// A [`Outcome::Denied`] observation.
    pub fn denied(action_id: ActionId, reason: impl Into<String>) -> Self {
        Self::new(action_id, Outcome::Denied { reason: reason.into() })
    }

    /// A foreground command stopped at its time limit, with what it had printed until then: an
    /// [`Outcome::Exec`] with no exit code, and a warning that says why. One that printed nothing
    /// is a [`SandboxError::Timeout`](crate::SandboxError::Timeout).
    pub fn timed_out(action_id: ActionId, stdout: String, stderr: String, limit_ms: u64) -> Self {
        let mut observation = Self::new(action_id, Outcome::Exec { exit_code: None, stdout, stderr });
        observation.duration_ms = limit_ms;
        observation.warnings.push(format!(
            "the command was stopped at its time limit of {} s; this is what it had printed",
            limit_ms as f64 / 1000.0
        ));
        observation
    }

    /// A [`Outcome::Failed`] observation.
    pub fn failed(action_id: ActionId, message: impl Into<String>) -> Self {
        Self::new(action_id, Outcome::Failed { message: message.into() })
    }
}
