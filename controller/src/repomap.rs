//! The repo map in the conversation (#8): the agent is given one at a session's first turn, and a
//! fresh one after the code changed a lot.
//!
//! It goes in as a system message, not into the instructions, so the prompt prefix the provider
//! caches never changes: a refresh is one more message at the end. Being a message, it is also
//! the first thing the brain's trimming cuts, and a refresh says it replaces the one before.

use std::collections::HashSet;

use breacher_contracts::{
    Action, ActionId, ActionRequest, Event, Message, Observation, Outcome, REPO_MAP_BUDGET, Role, SandboxAction,
    SandboxActionKind, TurnId, Verdict, WorkspaceDiff,
};

use crate::{Controller, cancellable, policy, sensitive};

/// How many files changed since the last map make it stale. The agent knows its own few edits;
/// a branch switch, a generator or a rename of a directory is what it can't see.
const LARGE_CHANGE: usize = 10;

const FIRST: &str = "Repo map of the workspace, to orient you before you open anything: the files the rest of the \
     code refers to most come first, each with the definitions that are used most and their lines. It can be out \
     of date, so read a file before relying on it.";

const REFRESH: &str = "The code has changed a lot since the repo map you were given; this one replaces it.";

/// How the [`Event::Error`] for a map that couldn't be built starts. The turn goes on without it,
/// so whoever takes an error for the end of the turn looks for this.
pub const NO_REPO_MAP: &str = "could not build the repo map";

/// What the agent has been told about the code, and what has changed since.
#[derive(Default)]
pub(crate) struct Freshness {
    given: bool,
    changed: HashSet<String>,
    /// A file was added or removed, or what changed is unknown.
    restructured: bool,
}

impl Freshness {
    fn note(&mut self, diff: &WorkspaceDiff) {
        for change in &diff.changes {
            self.changed.insert(change.path.clone());
            self.restructured |= change.before.is_none() || change.after.is_none();
        }
    }

    fn due(&self) -> bool {
        !self.given || self.restructured || self.changed.len() >= LARGE_CHANGE
    }

    fn gave(&mut self) {
        *self = Self { given: true, ..Self::default() };
    }
}

impl Controller {
    /// Takes what the turn that just ended changed into account, before the next one starts.
    /// Without checkpoints, only the files the agent's own edits named are known.
    pub(crate) async fn note_map_changes(&mut self) {
        match &self.turn_start {
            Some(start) => match self.sandbox.diff(start, None).await {
                Ok(diff) => self.map.note(&diff),
                Err(_) => self.map.restructured = true,
            },
            None => self.map.changed.extend(self.edited.iter().cloned()),
        }
    }

    /// What every repo map leaves out, whoever asks for it: the paths the project asks about before
    /// they are read, and the files that usually hold secrets, which a read asks about too (D-076).
    pub(crate) fn map_excludes(&self) -> Vec<String> {
        let asked = self.config.policy.ask_read.iter().map(|rule| rule.pattern.clone());
        asked.chain(sensitive::globs()).collect()
    }

    /// Gives the agent a repo map if it has none or the code changed a lot since, as a system
    /// message (it is scrubbed like every one). A map that can't be built is reported and not
    /// tried again until the code changes a lot.
    pub(crate) async fn give_map(&mut self, turn: &TurnId) {
        if !self.map.due() || !self.sandbox.capabilities().actions.contains(&SandboxActionKind::RepoMap) {
            return;
        }
        let first = !self.map.given;
        let action = SandboxAction::RepoMap { budget: REPO_MAP_BUDGET, exclude: self.map_excludes() };
        let request = ActionRequest {
            id: ActionId::new(format!("map-{turn}")),
            action: Action::Sandbox { action: action.clone() },
            reason: Some("the repo map the agent starts from".into()),
        };
        if !matches!(policy::gate(&request, &self.config.policy, &self.config.workspace.root).0, Verdict::Allow) {
            return;
        }
        let Some(answer) = cancellable(&self.cancel, self.sandbox.execute(request.id, action)).await else { return };
        self.map.gave();
        let failure = match answer {
            Ok(Observation { outcome: Outcome::Text { content }, .. }) if content.is_empty() => return,
            Ok(Observation { outcome: Outcome::Text { content }, .. }) => {
                let text = format!("{}\n\n{content}", if first { FIRST } else { REFRESH });
                let message = Message::text(Role::System, text, self.now());
                return self.record_message(turn, message, false).await;
            }
            Ok(Observation { outcome: Outcome::Failed { message }, .. }) => message,
            Ok(_) => "the sandbox answered with something else".to_string(),
            Err(err) => err.to_string(),
        };
        self.emit(Event::Error { turn: Some(turn.clone()), message: format!("{NO_REPO_MAP}: {failure}") });
    }
}
