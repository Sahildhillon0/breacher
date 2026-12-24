//! The language server's word on the files the agent edits (#8). The errors an edit adds are
//! told once, as a note at the next step; the ones still there when the turn ends join the
//! verify loop (#7) as one more check, within its budget and cap. An error is known by its code
//! and message, not its position, which an edit moves, and only what the agent's change added is
//! ever told: what the file already reported before the agent's first edit of it is not.
//!
//! Breacher never waits on a slow server for long: each question has a time limit, and an answer
//! that doesn't come is said so once and the turn goes on.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use breacher_contracts::{
    Action, ActionId, ActionRequest, Diagnostic, Event, Outcome, RedactionSource, SandboxAction, Severity, TurnId,
    Verdict,
};

use crate::{Controller, cancellable, checks, policy};

/// The pseudo-check the language server's errors stand in for, in the verify loop.
pub(crate) const CHECK: &str = "language server diagnostics";

/// The most errors a note or a check's output lists.
const MAX_LISTED: usize = 20;

type Kind = (Option<String>, String);

fn kind(diagnostic: &Diagnostic) -> Kind {
    (diagnostic.code.clone(), diagnostic.message.clone())
}

/// `items` without one match for each of `taken`.
fn minus(items: Vec<Diagnostic>, taken: &[Kind]) -> Vec<Diagnostic> {
    let mut left = taken.to_vec();
    items
        .into_iter()
        .filter(|item| match left.iter().position(|taken| *taken == kind(item)) {
            Some(at) => {
                left.swap_remove(at);
                false
            }
            None => true,
        })
        .collect()
}

fn errors(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diagnostics.into_iter().filter(|diagnostic| diagnostic.severity == Severity::Error).collect()
}

/// The errors as lines, `path:line:column: error[code]: message`.
pub(crate) fn listing(diagnostics: &[Diagnostic]) -> String {
    let mut lines: Vec<String> = diagnostics
        .iter()
        .take(MAX_LISTED)
        .map(|diagnostic| {
            let code = diagnostic.code.as_deref().map(|code| format!("[{code}]")).unwrap_or_default();
            let at = diagnostic.range.start;
            format!("{}:{}:{}: error{code}: {}", diagnostic.path, at.line, at.column, diagnostic.message)
        })
        .collect();
    if diagnostics.len() > MAX_LISTED {
        lines.push(format!("… and {} more", diagnostics.len() - MAX_LISTED));
    }
    lines.join("\n")
}

/// What the language server reported for each file the agent edited: the errors there were
/// before its first edit, and the ones it has been told about since.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    before: HashMap<String, Vec<Kind>>,
    told: HashMap<String, Vec<Kind>>,
    /// Files whose question before the first edit got no answer in time (a server still
    /// starting). What they report can't be told from what the agent added, so no baseline is
    /// taken after an edit and the verify loop leaves them alone.
    unknown: HashSet<String>,
    slow: bool,
}

impl Watch {
    fn knows(&self, path: &str) -> bool {
        self.before.contains_key(path)
    }

    fn set_before(&mut self, path: &str, errors: &[Diagnostic]) {
        self.before.insert(path.to_string(), errors.iter().map(kind).collect());
    }

    /// The errors in `errors` that weren't there before the agent's first edit of `path`.
    fn added(&self, path: &str, errors: Vec<Diagnostic>) -> Vec<Diagnostic> {
        minus(errors, self.before.get(path).map_or(&[], Vec::as_slice))
    }

    /// The errors in `added` the agent hasn't been told about; what it is told now counts as
    /// told, and an error it fixed is told again if it comes back.
    fn untold(&mut self, path: &str, added: Vec<Diagnostic>) -> Vec<Diagnostic> {
        let fresh = minus(added.clone(), self.told.get(path).map_or(&[], Vec::as_slice));
        self.told.insert(path.to_string(), added.iter().map(kind).collect());
        fresh
    }
}

/// What asking the server about one file came to.
enum Asked {
    Errors {
        errors: Vec<Diagnostic>,
        settled: bool,
    },
    /// The server couldn't say (a file it doesn't know yet, a failed request).
    Failed,
    /// No server to ask, or the gate would have asked first, which Breacher doesn't do for itself.
    NoServer,
    /// No answer in time, or the turn was cancelled.
    Slow,
}

/// The path a patch or a write changes.
pub(crate) fn edit_path(action: &SandboxAction) -> Option<&str> {
    match action {
        SandboxAction::WriteFile { path, .. } | SandboxAction::Patch { path, .. } => Some(path),
        _ => None,
    }
}

impl Controller {
    /// Whether the sandbox runs language servers.
    pub(crate) fn lsp_available(&self) -> bool {
        self.sandbox.capabilities().lsp
    }

    async fn ask_diagnostics(&self, turn: &TurnId, path: &str) -> Asked {
        let action = SandboxAction::Diagnostics { paths: vec![path.to_string()] };
        let request = ActionRequest {
            id: ActionId::new(format!("lsp-{turn}-{path}")),
            action: Action::Sandbox { action: action.clone() },
            reason: Some("the language server's view of an edited file".into()),
        };
        if !matches!(policy::gate(&request, &self.config.policy, &self.config.workspace.root).0, Verdict::Allow) {
            return Asked::NoServer;
        }
        let asking =
            tokio::time::timeout(self.config.diagnostics_wait, self.sandbox.execute(request.id.clone(), action));
        let Some(Ok(answer)) = cancellable(&self.cancel, asking).await else { return Asked::Slow };
        let Ok(observation) = answer else { return Asked::NoServer };
        match observation.outcome {
            Outcome::Diagnostics { diagnostics, settled } => {
                let source = RedactionSource::CheckOutput { command: CHECK.into() };
                let errors = errors(diagnostics)
                    .into_iter()
                    .map(|mut diagnostic| {
                        diagnostic.message = self.scrubbed(Some(turn), &diagnostic.message, &source);
                        diagnostic
                    })
                    .collect();
                Asked::Errors { errors, settled }
            }
            Outcome::Failed { .. } => Asked::Failed,
            _ => Asked::NoServer,
        }
    }

    /// Before the first edit of `path`: what the server already reports for it.
    pub(crate) async fn lsp_baseline(&mut self, turn: &TurnId, path: &str) {
        if !self.lsp_available() || self.watch.knows(path) || self.watch.unknown.contains(path) {
            return;
        }
        match self.ask_diagnostics(turn, path).await {
            Asked::Errors { errors, .. } => self.watch.set_before(path, &errors),
            Asked::Failed => self.watch.set_before(path, &[]),
            Asked::Slow => {
                self.watch.unknown.insert(path.to_string());
            }
            Asked::NoServer => {}
        }
    }

    /// After an edit of `path` ran: the errors it added, as a note for the agent's next step.
    pub(crate) async fn lsp_after_edit(&mut self, turn: &TurnId, path: &str) {
        if !self.lsp_available() {
            return;
        }
        let known = self.watch.knows(path);
        match self.ask_diagnostics(turn, path).await {
            Asked::Errors { errors, settled } => {
                self.watch.slow = false;
                let added = self.watch.added(path, errors);
                let fresh = self.watch.untold(path, added);
                if fresh.is_empty() {
                    return;
                }
                let mut note =
                    format!("The language server reports new errors after your edit of `{path}`:\n{}", listing(&fresh));
                if !known {
                    note.push_str(
                        "\n(It wasn't ready before your edit, so some of these may have been there already.)",
                    );
                }
                if !settled {
                    note.push_str("\n(It hadn't finished checking, so there may be more.)");
                }
                self.notes.push(note);
            }
            Asked::Slow => {
                if !std::mem::replace(&mut self.watch.slow, true) {
                    self.notes.push(format!(
                        "The language server did not answer in time for `{path}`, so its diagnostics were not \
                         checked; Breacher carried on without them."
                    ));
                }
            }
            Asked::Failed | Asked::NoServer => {}
        }
    }

    /// The end of a turn: the errors the agent's edits added that are still there, as one more
    /// check in the verify loop. `None` when the server said nothing about any edited file.
    /// `announced`: the checks' start was, by the project's own checks before it.
    pub(crate) async fn lsp_check(&mut self, turn: &TurnId, announced: bool) -> Option<checks::Ran> {
        if !self.lsp_available() || self.edited.is_empty() {
            return None;
        }
        let started = Instant::now();
        let mut failing = Vec::new();
        let (mut answered, mut settled) = (false, true);
        for path in self.edited.clone() {
            match self.ask_diagnostics(turn, &path).await {
                Asked::Errors { errors, settled: done } => {
                    answered = true;
                    settled &= done;
                    if !self.watch.unknown.contains(&path) {
                        failing.extend(self.watch.added(&path, errors));
                    }
                }
                Asked::Slow => settled = false,
                Asked::Failed | Asked::NoServer => {}
            }
        }
        if !answered {
            return None;
        }
        let mut output = if failing.is_empty() { "no new errors".to_string() } else { listing(&failing) };
        if !settled {
            output.push_str("\n(the server hadn't finished checking some files)");
        }
        let exit_code = Some(i32::from(!failing.is_empty()));
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if !announced {
            self.emit(Event::ChecksStarted { turn: turn.clone() });
        }
        self.emit(Event::CheckRun {
            turn: turn.clone(),
            command: CHECK.into(),
            exit_code,
            duration_ms,
            output: output.clone(),
        });
        Some(checks::Ran { command: CHECK.into(), exit_code, output, passed: failing.is_empty(), timed_out: false })
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{Position, Range};

    use super::*;

    fn error(path: &str, line: u32, code: &str, message: &str) -> Diagnostic {
        let at = Position { line, column: 1 };
        Diagnostic {
            path: path.into(),
            range: Range { start: at, end: at },
            severity: Severity::Error,
            message: message.into(),
            code: Some(code.into()),
        }
    }

    #[test]
    fn only_what_the_edit_added_is_new_and_a_moved_error_is_the_same_error() {
        let mut watch = Watch::default();
        watch.set_before("a.rs", &[error("a.rs", 3, "E1", "old")]);
        let now = vec![error("a.rs", 9, "E1", "old"), error("a.rs", 4, "E2", "new")];
        let added = watch.added("a.rs", now);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].message, "new", "the old error moved down the file, and is not new");
    }

    #[test]
    fn a_second_copy_of_an_error_that_was_there_once_is_new() {
        let mut watch = Watch::default();
        watch.set_before("a.rs", &[error("a.rs", 1, "E1", "same")]);
        let now = vec![error("a.rs", 1, "E1", "same"), error("a.rs", 8, "E1", "same")];
        assert_eq!(watch.added("a.rs", now).len(), 1);
    }

    #[test]
    fn an_error_is_told_once_until_it_is_fixed_and_comes_back() {
        let mut watch = Watch::default();
        let broken = || vec![error("a.rs", 2, "E2", "new")];
        assert_eq!(watch.untold("a.rs", broken()).len(), 1);
        assert!(watch.untold("a.rs", broken()).is_empty(), "already told");
        assert!(watch.untold("a.rs", vec![]).is_empty());
        assert_eq!(watch.untold("a.rs", broken()).len(), 1, "fixed, then broken again");
    }

    #[test]
    fn only_errors_count_and_a_long_list_is_counted() {
        let mut warning = error("a.rs", 1, "W1", "unused");
        warning.severity = Severity::Warning;
        assert!(errors(vec![warning]).is_empty());
        let many: Vec<Diagnostic> = (0..25).map(|n| error("a.rs", n + 1, "E", &format!("m{n}"))).collect();
        let text = listing(&many);
        assert_eq!(text.lines().count(), MAX_LISTED + 1);
        assert!(text.ends_with("… and 5 more"));
        assert!(text.starts_with("a.rs:1:1: error[E]: m0"));
    }
}
