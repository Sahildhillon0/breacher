//! Actions the agent can propose. The controller routes on [`Action`].

use serde::{Deserialize, Serialize};

use crate::{ActionId, JobId, SourceId};

/// An action executed by the [`Sandbox`](crate::Sandbox).
///
/// Paths are workspace-relative and `/`-separated on every OS. The sandbox resolves them and
/// must refuse anything that escapes the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SandboxAction {
    /// Run a shell command inside the sandbox.
    Exec {
        /// The command line, interpreted by the sandbox's shell.
        command: String,
        /// Working directory, workspace-relative. `None` = workspace root.
        cwd: Option<String>,
        /// Requested time limit. The sandbox may enforce a lower one.
        timeout_ms: Option<u64>,
        /// Start the command as a background job and return at once with its id (needs
        /// [`SandboxCapabilities::jobs`](crate::SandboxCapabilities::jobs)). Absent in records
        /// written before Stage 6, hence the default.
        #[serde(default)]
        background: bool,
    },
    /// Say whether a background job is still running, and how it ended.
    JobStatus {
        /// The job.
        job: JobId,
    },
    /// The last part of a background job's output.
    JobOutput {
        /// The job.
        job: JobId,
        /// How many bytes to show from the end of each of stdout and stderr. The sandbox may
        /// show fewer.
        tail_bytes: u64,
    },
    /// Stop a background job and everything it started.
    JobStop {
        /// The job.
        job: JobId,
    },
    /// Read a text file.
    ReadFile {
        /// Workspace-relative path.
        path: String,
    },
    /// Create or replace a text file.
    WriteFile {
        /// Workspace-relative path.
        path: String,
        /// The full new contents.
        content: String,
    },
    /// Change a text file by search/replace edits, against the state the agent last read
    /// ([`Outcome::File`](crate::Outcome::File)'s hash). `WriteFile` stays for new files.
    ///
    /// * the file must exist, be a regular file, and not be a symbolic link (never followed);
    /// * if its hash isn't `expected_hash`, nothing changes and the observation fails with the
    ///   file's current hash: a stale edit never clobbers;
    /// * the edits apply in order, each to the result of the ones before; each `search` must
    ///   match exactly once, and zero or several matches fail, saying which edit;
    /// * all the edits apply, or none do; the file is replaced at once, with its mode kept.
    ///
    /// On success the observation is [`Outcome::Patched`](crate::Outcome::Patched): a unified
    /// diff of what changed and the file's new hash.
    Patch {
        /// Workspace-relative path.
        path: String,
        /// The edits, in order.
        edits: Vec<Edit>,
        /// The file's hash as the agent last saw it: the lowercase hex SHA-256 of its raw bytes.
        expected_hash: String,
    },
    /// List a directory.
    ListDir {
        /// Workspace-relative path. `""` or `"."` = workspace root.
        path: String,
    },
    /// What the language server reports as wrong in these files, as they are on disk now:
    /// errors, warnings and hints, each with a [`Position`]. The files must be inside the
    /// workspace and `paths` must not be empty. Read-only. The answer is
    /// [`Outcome::Diagnostics`](crate::Outcome::Diagnostics), which says when the server hadn't
    /// settled in the time allowed.
    Diagnostics {
        /// Workspace-relative paths.
        paths: Vec<String>,
    },
    /// Where the symbol at a position is defined. Read-only. The answer is
    /// [`Outcome::Locations`](crate::Outcome::Locations).
    Definition {
        /// Workspace-relative path.
        path: String,
        /// The position of the symbol.
        position: Position,
    },
    /// Where the symbol at a position is used. Read-only. The answer is
    /// [`Outcome::Locations`](crate::Outcome::Locations).
    References {
        /// Workspace-relative path.
        path: String,
        /// The position of the symbol.
        position: Position,
        /// Whether the symbol's own declaration is among the answers.
        include_declaration: bool,
    },
    /// What the language server says about the symbol at a position: its type and docs.
    /// Read-only. The answer is [`Outcome::Hover`](crate::Outcome::Hover).
    Hover {
        /// Workspace-relative path.
        path: String,
        /// The position of the symbol.
        position: Position,
    },
    /// A compact outline of the workspace's source, to orient the agent: the files that matter
    /// most, each with the symbols the rest of the workspace refers to most, cut to `budget`.
    /// Read-only. The answer is [`Outcome::Text`](crate::Outcome::Text): one block per file,
    /// the most important first.
    RepoMap {
        /// The most the outline may take, in tokens, counted as four bytes to a token. 0 is
        /// refused.
        budget: u32,
        /// Workspace-relative globs of files the outline leaves out, however they rank: the
        /// ones the project policy asks about before they are read, and the files that usually
        /// hold secrets.
        #[serde(default)]
        exclude: Vec<String>,
    },

    /// The web requests the intercepting proxy has captured so far (Stage 19, #22). Read-only. The
    /// answer is [`Outcome::Text`](crate::Outcome::Text): the exchanges as JSON.
    Intercepted,

    /// Re-send a (possibly mutated) request through the intercepting proxy (Stage 19, #22), checked
    /// against the scope first. The answer is [`Outcome::Text`](crate::Outcome::Text): the resulting
    /// exchange as JSON.
    Replay {
        /// The request to send.
        request: crate::ReplayRequest,
    },
}

/// A place in a text file, as the agent counts it: **1-based line, 1-based column counted in
/// Unicode scalar values** (what a person sees as characters; a tab is one column), in the file
/// as read by [`SandboxAction::ReadFile`]. Line 0 or column 0 is refused. The sandbox converts to
/// the language server's UTF-16 offsets at the edge and back, so no caller ever sees UTF-16.
/// A column past the end of its line means the end of the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Position {
    /// The line, from 1.
    pub line: u32,
    /// The column, from 1, in Unicode scalar values.
    pub column: u32,
}

/// One edit of a [`SandboxAction::Patch`]: `search` is replaced by `replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// Text that must occur exactly once in the file (after the edits before this one).
    pub search: String,
    /// What it becomes.
    pub replace: String,
}

/// The kind of a [`SandboxAction`], without its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxActionKind {
    /// [`SandboxAction::Exec`]
    Exec,
    /// [`SandboxAction::ReadFile`]
    ReadFile,
    /// [`SandboxAction::WriteFile`]
    WriteFile,
    /// [`SandboxAction::Patch`]
    Patch,
    /// [`SandboxAction::ListDir`]
    ListDir,
    /// [`SandboxAction::JobStatus`]
    JobStatus,
    /// [`SandboxAction::JobOutput`]
    JobOutput,
    /// [`SandboxAction::JobStop`]
    JobStop,
    /// [`SandboxAction::Diagnostics`]
    Diagnostics,
    /// [`SandboxAction::Definition`]
    Definition,
    /// [`SandboxAction::References`]
    References,
    /// [`SandboxAction::Hover`]
    Hover,
    /// [`SandboxAction::RepoMap`]
    RepoMap,
    /// [`SandboxAction::Intercepted`]
    Intercepted,
    /// [`SandboxAction::Replay`]
    Replay,
}

/// The budget of a repo map nobody sized, in tokens: what the agent gets when it asks without one,
/// and what a session starts with.
pub const REPO_MAP_BUDGET: u32 = 1_024;

impl SandboxActionKind {
    /// The language-server kinds, which a backend lists together or not at all
    /// ([`SandboxCapabilities::lsp`](crate::SandboxCapabilities::lsp)).
    pub const LSP: [SandboxActionKind; 4] = [Self::Diagnostics, Self::Definition, Self::References, Self::Hover];

    /// Every kind, in a stable order.
    pub const ALL: [SandboxActionKind; 15] = [
        Self::Exec,
        Self::ReadFile,
        Self::WriteFile,
        Self::Patch,
        Self::ListDir,
        Self::JobStatus,
        Self::JobOutput,
        Self::JobStop,
        Self::Diagnostics,
        Self::Definition,
        Self::References,
        Self::Hover,
        Self::RepoMap,
        Self::Intercepted,
        Self::Replay,
    ];
}

impl SandboxAction {
    /// The kind of this action.
    pub fn kind(&self) -> SandboxActionKind {
        match self {
            Self::Exec { .. } => SandboxActionKind::Exec,
            Self::ReadFile { .. } => SandboxActionKind::ReadFile,
            Self::WriteFile { .. } => SandboxActionKind::WriteFile,
            Self::Patch { .. } => SandboxActionKind::Patch,
            Self::ListDir { .. } => SandboxActionKind::ListDir,
            Self::JobStatus { .. } => SandboxActionKind::JobStatus,
            Self::JobOutput { .. } => SandboxActionKind::JobOutput,
            Self::JobStop { .. } => SandboxActionKind::JobStop,
            Self::Diagnostics { .. } => SandboxActionKind::Diagnostics,
            Self::Definition { .. } => SandboxActionKind::Definition,
            Self::References { .. } => SandboxActionKind::References,
            Self::Hover { .. } => SandboxActionKind::Hover,
            Self::RepoMap { .. } => SandboxActionKind::RepoMap,
            Self::Intercepted => SandboxActionKind::Intercepted,
            Self::Replay { .. } => SandboxActionKind::Replay,
        }
    }

    /// Whether the action is a language-server query: read-only, and free in every mode.
    pub fn is_lsp(&self) -> bool {
        self.kind().is_lsp()
    }

    /// Whether the action can change state. `Exec` counts as mutating.
    pub fn is_mutating(&self) -> bool {
        matches!(self, Self::Exec { .. } | Self::WriteFile { .. } | Self::Patch { .. } | Self::Replay { .. })
    }

    /// Whether the action can change the workspace's files, so a checkpoint comes before it:
    /// `WriteFile`, `Patch` and every `Exec`, foreground or background.
    pub fn changes_files(&self) -> bool {
        matches!(self, Self::Exec { .. } | Self::WriteFile { .. } | Self::Patch { .. })
    }
}

impl SandboxActionKind {
    /// Whether this is one of the language-server kinds, [`SandboxActionKind::LSP`].
    pub fn is_lsp(self) -> bool {
        Self::LSP.contains(&self)
    }

    /// Whether this needs the network proxy and an engagement scope (Stage 19, #22): the
    /// intercepting-proxy actions, which only a backend with a scoped proxy offers.
    pub fn needs_proxy(self) -> bool {
        matches!(self, Self::Intercepted | Self::Replay)
    }
}

/// A structured entry written to a knowledge source (session note, memory record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeEntry {
    /// Short title.
    pub title: String,
    /// Markdown body.
    pub body: String,
    /// Free-form tags.
    pub tags: Vec<String>,
}

/// An action handled by [`Knowledge`](crate::Knowledge).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KnowledgeAction {
    /// Call one of a source's tools (see [`ToolSpec`](crate::ToolSpec)). Whether it mutates is
    /// declared by the tool spec, which the controller consults for policy.
    Call {
        /// The source that owns the tool.
        source: SourceId,
        /// Tool name, as in its [`ToolSpec`](crate::ToolSpec).
        tool: String,
        /// Tool arguments, matching the tool's input schema.
        args: serde_json::Value,
    },
    /// Write a structured entry (e.g. session write-back). Always mutating.
    Record {
        /// Target source.
        source: SourceId,
        /// What to write.
        entry: KnowledgeEntry,
    },
}

/// Anything the agent can ask to do. The controller routes on the variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum Action {
    /// Routed to the [`Sandbox`](crate::Sandbox).
    Sandbox {
        /// The action.
        action: SandboxAction,
    },
    /// Routed to [`Knowledge`](crate::Knowledge).
    Knowledge {
        /// The action.
        action: KnowledgeAction,
    },
    /// A subagent: one task run by a worker of its own, in its own place (D-199, D-201).
    Subagent {
        /// What the worker is asked to do, and what to answer with.
        task: String,
    },
    /// A tool call that can't become an action: a tool that wasn't offered in that request
    /// (e.g. `exec` while planning), or input that doesn't fit the tool. Never routed and never
    /// asked about: the controller refuses it with `why`, so the model gets its error as the
    /// call's result and the turn goes on. Kept as the model sent it, so the history can show
    /// the call again.
    Unavailable {
        /// The tool name the model called (a valid tool name; others stay errors).
        tool: String,
        /// The input it sent.
        input: serde_json::Value,
        /// Why it can't run, in words the model can act on.
        why: String,
    },
}

/// A proposed action with its identity and the agent's stated reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    /// Correlates the request with its observation.
    pub id: ActionId,
    /// What to do.
    pub action: Action,
    /// Why the agent wants it (shown in approval prompts). Untrusted.
    pub reason: Option<String>,
}
