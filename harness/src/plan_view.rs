//! The plan view (plan mode, #2, D-087): the plan the agent proposed, step by step (a patch as
//! its diff, a command as its text), and the user's answer: approve it whole or with steps
//! removed and commands edited, reject it, or send feedback for a new plan. No I/O: the answer
//! goes back through the pending approval.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use breacher_contracts::{Plan, PlanStep, PlanVerdict};

use crate::app::types_text;

/// What is being typed in the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Typing {
    /// A new command for the selected step.
    Command(String),
    /// Feedback for a new plan.
    Feedback(String),
}

/// The view's state, while a plan waits for the user.
#[derive(Debug)]
pub(crate) struct PlanView {
    pub(crate) plan: Plan,
    pub(crate) selected: usize,
    /// Steps the user took out.
    pub(crate) removed: Vec<String>,
    /// Commands the user changed, by step.
    pub(crate) edited: Vec<(String, String)>,
    pub(crate) typing: Option<Typing>,
    /// Why the last key did nothing.
    pub(crate) error: Option<String>,
    /// Rows scrolled down; the draw stops it at the end.
    pub(crate) scroll: usize,
    /// The next draw brings the selected step into view: a key is about to act on it.
    pub(crate) reveal: bool,
}

impl PlanView {
    pub(crate) fn new(plan: Plan) -> Self {
        Self {
            plan,
            selected: 0,
            removed: Vec::new(),
            edited: Vec::new(),
            typing: None,
            error: None,
            scroll: 0,
            reveal: false,
        }
    }

    /// The command a step runs now: as edited, or as proposed.
    pub(crate) fn command<'a>(&'a self, step: &'a PlanStep) -> Option<&'a str> {
        let PlanStep::Exec { id, command, .. } = step else { return None };
        Some(self.edited.iter().find(|(edited, _)| edited == id).map_or(command.as_str(), |(_, c)| c.as_str()))
    }

    /// The plan as the user would approve it now.
    pub(crate) fn approved(&self) -> Plan {
        let steps = self
            .plan
            .steps
            .iter()
            .filter(|step| !self.removed.iter().any(|id| id == step.id()))
            .map(|step| {
                let mut step = step.clone();
                if let PlanStep::Exec { id, command, .. } = &mut step {
                    if let Some((_, new)) = self.edited.iter().find(|(edited, _)| edited == id) {
                        command.clone_from(new);
                    }
                }
                step
            })
            .collect();
        Plan { summary: self.plan.summary.clone(), steps }
    }

    /// Pasted text, for the command or the feedback being typed; without one it does nothing.
    pub(crate) fn paste(&mut self, pasted: &str) {
        if let Some(Typing::Command(text) | Typing::Feedback(text)) = self.typing.as_mut() {
            text.push_str(pasted);
        }
    }

    /// A key: the answer, when it is one.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<PlanVerdict> {
        self.error = None;
        if let Some(typing) = self.typing.as_mut() {
            let text = match typing {
                Typing::Command(text) | Typing::Feedback(text) => text,
            };
            match key.code {
                KeyCode::Esc => self.typing = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Char(c) if types_text(&key) => text.push(c),
                KeyCode::Enter => return self.finish_typing(),
                _ => {}
            }
            return None;
        }
        let steps = self.plan.steps.len();
        self.reveal = !matches!(key.code, KeyCode::PageDown | KeyCode::PageUp);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(steps.saturating_sub(1)),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Char('d') => self.toggle_removed(),
            KeyCode::Char('e') => match self.plan.steps.get(self.selected) {
                Some(step @ PlanStep::Exec { .. }) => {
                    let now = self.command(step).unwrap_or_default().to_string();
                    self.typing = Some(Typing::Command(now));
                }
                Some(PlanStep::Patch { .. }) => {
                    self.error = Some("a patch can't be edited here: send feedback (f) for a new plan".into());
                }
                None => {}
            },
            KeyCode::Char('f') => self.typing = Some(Typing::Feedback(String::new())),
            KeyCode::Char('a') | KeyCode::Enter => {
                if self.removed.len() == steps {
                    self.error = Some("every step is removed: reject the plan (r) instead".into());
                    return None;
                }
                return Some(PlanVerdict::Approved(self.approved()));
            }
            KeyCode::Char('r') | KeyCode::Esc => return Some(PlanVerdict::Rejected),
            _ => {}
        }
        None
    }

    fn toggle_removed(&mut self) {
        let Some(id) = self.plan.steps.get(self.selected).map(|step| step.id().to_string()) else { return };
        match self.removed.iter().position(|removed| *removed == id) {
            Some(at) => {
                self.removed.remove(at);
            }
            None => self.removed.push(id),
        }
    }

    fn finish_typing(&mut self) -> Option<PlanVerdict> {
        match self.typing.take()? {
            Typing::Feedback(text) if text.trim().is_empty() => {
                self.error = Some("type what should change, or esc".into());
                self.typing = Some(Typing::Feedback(text));
                None
            }
            Typing::Feedback(text) => Some(PlanVerdict::Feedback(text.trim().to_string())),
            Typing::Command(text) => {
                let step = self.plan.steps.get(self.selected)?;
                let id = step.id().to_string();
                let text = text.trim().to_string();
                self.edited.retain(|(edited, _)| *edited != id);
                match step {
                    PlanStep::Exec { command, .. } if *command == text => {}
                    _ if text.is_empty() => self.error = Some("a command can't be empty: remove the step (d)".into()),
                    _ => self.edited.push((id, text)),
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::Edit;

    use super::*;
    use crate::app::tests::key;

    fn plan() -> Plan {
        Plan {
            summary: "Fix the test".into(),
            steps: vec![
                PlanStep::Patch {
                    id: "s1".into(),
                    path: "a.rs".into(),
                    edits: vec![Edit { search: "a".into(), replace: "b".into() }],
                    expected_hash: "h".into(),
                    expect: None,
                },
                PlanStep::Exec {
                    id: "s2".into(),
                    command: "cargo test".into(),
                    cwd: None,
                    timeout_ms: None,
                    expect: None,
                    expect_failure: false,
                },
                PlanStep::Exec {
                    id: "s3".into(),
                    command: "cargo fmt".into(),
                    cwd: None,
                    timeout_ms: None,
                    expect: None,
                    expect_failure: false,
                },
            ],
        }
    }

    fn press(view: &mut PlanView, code: KeyCode) -> Option<PlanVerdict> {
        view.key(key(code))
    }

    fn typed(view: &mut PlanView, text: &str) {
        for c in text.chars() {
            press(view, KeyCode::Char(c));
        }
    }

    #[test]
    fn approved_whole_or_with_steps_removed_and_a_command_edited() {
        let mut view = PlanView::new(plan());
        assert_eq!(press(&mut view, KeyCode::Char('a')), Some(PlanVerdict::Approved(plan())));
        let mut view = PlanView::new(plan());
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Char('d'));
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Char('e'));
        typed(&mut view, " --check");
        assert_eq!(press(&mut view, KeyCode::Enter), None, "Enter ends the edit, it doesn't approve");
        let Some(PlanVerdict::Approved(approved)) = press(&mut view, KeyCode::Enter) else { panic!() };
        let ids: Vec<&str> = approved.steps.iter().map(PlanStep::id).collect();
        assert_eq!(ids, ["s1", "s3"]);
        assert!(matches!(&approved.steps[1], PlanStep::Exec { command, .. } if command == "cargo fmt --check"));
    }

    #[test]
    fn a_removed_step_comes_back_and_patches_cant_be_edited() {
        let mut view = PlanView::new(plan());
        press(&mut view, KeyCode::Char('d'));
        press(&mut view, KeyCode::Char('d'));
        assert!(view.removed.is_empty());
        press(&mut view, KeyCode::Char('e'));
        assert!(view.error.as_deref().unwrap().contains("can't be edited"));
        assert!(view.typing.is_none());
        for _ in 0..3 {
            press(&mut view, KeyCode::Char('d'));
            press(&mut view, KeyCode::Down);
        }
        assert_eq!(press(&mut view, KeyCode::Char('a')), None, "nothing left to approve");
    }

    #[test]
    fn feedback_is_typed_in_the_view_and_rejecting_is_one_key() {
        let mut view = PlanView::new(plan());
        press(&mut view, KeyCode::Char('f'));
        assert_eq!(press(&mut view, KeyCode::Enter), None, "empty feedback isn't sent");
        typed(&mut view, "use a migration instead");
        assert_eq!(press(&mut view, KeyCode::Enter), Some(PlanVerdict::Feedback("use a migration instead".into())));
        let mut view = PlanView::new(plan());
        press(&mut view, KeyCode::Char('f'));
        typed(&mut view, "a");
        assert_eq!(press(&mut view, KeyCode::Esc), None, "esc leaves the feedback, not the plan");
        assert_eq!(press(&mut view, KeyCode::Char('r')), Some(PlanVerdict::Rejected));
    }
}
