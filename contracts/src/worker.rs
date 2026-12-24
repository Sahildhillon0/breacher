//! The [`Workers`] contract: where a subagent works.

use std::sync::Arc;

use async_trait::async_trait;

use crate::{Sandbox, WorkspaceInfo};

/// A place for one worker: its own sandbox and the workspace it sees. In the harness it is a
/// git worktree on a `breacher/worker-N` branch, sandboxed, with the same project policy.
pub struct WorkerPlace {
    /// The sandbox the worker acts in.
    pub sandbox: Arc<dyn Sandbox>,
    /// The workspace rooted there: the same project, another checkout.
    pub workspace: WorkspaceInfo,
    /// Gives the place back once the worker is over; `None` when there is nothing to give back.
    /// The last field, so it is dropped after the sandbox.
    pub lease: Option<Box<dyn WorkerLease>>,
}

/// What a worker's place is given back with, so a place nothing was done in doesn't stay.
///
/// Contract:
/// * whoever runs the worker drops the place's sandbox, and everything using it, before the
///   lease: a running command or an open file can keep the place from being removed;
/// * a place with any work in it (a commit, a changed or a new file) is kept, and so is one that
///   can't be checked;
/// * a lease dropped without [`release`](WorkerLease::release) (an interrupted worker) does the
///   same by itself, without blocking the thread that drops it.
#[async_trait]
pub trait WorkerLease: Send + Sync {
    /// Gives the place back, or says what work is kept there; `None` when nothing is.
    async fn release(self: Box<Self>) -> Option<WorkerWork>;
}

/// The work a worker left in its place, for the lead to review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerWork {
    /// The branch it is on, e.g. `breacher/worker-1`.
    pub branch: String,
    /// What changed, in short (a diffstat), or that it can't be told.
    pub changes: String,
}

impl std::fmt::Debug for WorkerPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerPlace").field("workspace", &self.workspace).field("sandbox", &"…").finish_non_exhaustive()
    }
}

/// Makes places for subagents (D-201). The controller asks for one per worker; the harness is
/// the only implementation, since it owns worktrees and sandboxes.
#[async_trait]
pub trait Workers: Send + Sync + std::fmt::Debug {
    /// A fresh place for one worker, or why there is none (a full disk, a workspace that isn't
    /// a git repository, a sandbox that won't start).
    async fn worker(&self) -> Result<WorkerPlace, WorkerError>;
}

/// Why a worker couldn't start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorkerError(pub String);
