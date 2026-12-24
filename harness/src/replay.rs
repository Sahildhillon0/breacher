//! Session replay (#4, Stage 14): a read-only timeline of a stored session, opened from the
//! `ctrl-s` list with `v`. It shows the messages, every action with its verdict and who or what
//! approved it, the diffs and outputs, the network requests and the checkpoints, each with its
//! timestamp. It never resumes or changes the session: the store is only read, and nothing here
//! sends anything back.
//!
//! Keys: `j`/`k` or `↑`/`↓` step through the timeline, `pgdn`/`pgup` ten steps, `home`/`end` the
//! ends, `space`/`b` a screen on or back (a step can be taller than the screen), `esc` (or `q`)
//! close.

use breacher_contracts::{
    ActionRecord, ActionRequest, ApprovedBy, Content, Message, NetRequest, PlanStep, Role, SessionRecord, Timestamp,
    Verdict,
};
use crossterm::event::{KeyCode, KeyEvent};

use crate::audit::{result_words, unfinished};
use crate::policy_view::Tone;

/// How many steps a page moves.
const PAGE: usize = 10;

/// One step of the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    tone: Tone,
    title: String,
    body: Vec<String>,
}

/// What a key in the replay asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayKey {
    Nothing,
    Close,
}

/// The replay view: a stored session as a list of steps, one chosen.
#[derive(Debug, Clone)]
pub(crate) struct ReplayView {
    items: Vec<Item>,
    /// The timeline wrapped to the width it was last drawn at.
    rows: Rows,
    /// The rows the last draw had room for.
    page: usize,
    /// The first row shown, once scrolled by screens; else the chosen step decides.
    top: Option<usize>,
    /// The step chosen.
    pub(crate) selected: usize,
}

/// The timeline as rows of the screen.
#[derive(Debug, Clone, Default)]
struct Rows {
    width: usize,
    /// Each row, and the step it is part of.
    rows: Vec<(Tone, String, usize)>,
    /// The row each step starts on.
    starts: Vec<usize>,
}

impl Rows {
    fn new(items: &[Item], width: usize) -> Self {
        let mut wrapped = Self { width, ..Self::default() };
        for (index, item) in items.iter().enumerate() {
            wrapped.starts.push(wrapped.rows.len());
            wrapped.rows.extend(rows_of(&item.title, "  ", width).map(|row| (item.tone, row, index)));
            for line in &item.body {
                wrapped.rows.extend(rows_of(line, "    ", width).map(|row| (item.tone, row, index)));
            }
        }
        wrapped
    }
}

/// `text` made safe and wrapped, each row after `indent`.
fn rows_of(text: &str, indent: &'static str, width: usize) -> impl Iterator<Item = String> {
    let rows = crate::ui::safe_rows(text, width.saturating_sub(indent.len()));
    rows.into_iter().map(move |row| format!("{indent}{row}"))
}

impl ReplayView {
    /// The timeline of a stored session.
    pub(crate) fn new(record: SessionRecord) -> Self {
        // Everything in time order; at the same time a message comes before the action it
        // proposed or answered (messages are numbered first).
        let mut timed: Vec<(u64, u8, Item)> = Vec::new();
        for message in &record.messages {
            if let Some(item) = message_item(message) {
                timed.push((message.at.0, 0, item));
            }
        }
        for action in &record.actions {
            timed.push((action.at.0, 1, action_item(action)));
        }
        for (request, at) in unfinished(&record) {
            timed.push((at.0, 1, unfinished_item(request, at)));
        }
        timed.sort_by_key(|(at, kind, _)| (*at, *kind));
        let items = timed.into_iter().map(|(_, _, item)| item).collect();
        Self { items, rows: Rows::default(), page: 1, top: None, selected: 0 }
    }

    /// How many steps the timeline has.
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    /// Handles one key.
    pub(crate) fn key(&mut self, key: KeyEvent) -> ReplayKey {
        let last = self.items.len().saturating_sub(1);
        // Two rows of the last screen stay in sight.
        let screen = isize::try_from(self.page.saturating_sub(2).max(1)).unwrap_or(1);
        match key.code {
            KeyCode::Char(' ') => {
                self.scroll(screen);
                return ReplayKey::Nothing;
            }
            KeyCode::Char('b') => {
                self.scroll(-screen);
                return ReplayKey::Nothing;
            }
            _ => self.top = None,
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return ReplayKey::Close,
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::PageDown => self.selected = (self.selected + PAGE).min(last),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(PAGE),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            _ => {}
        }
        ReplayKey::Nothing
    }

    /// Scrolls the timeline by `by` rows. The chosen step stays the chosen one while any of it is
    /// in sight, else it is the one at that edge, so stepping goes on from there.
    pub(crate) fn scroll(&mut self, by: isize) {
        let top = self.first_row().saturating_add_signed(by).min(self.rows.rows.len().saturating_sub(self.page));
        self.top = Some(top);
        let shown = self.rows.rows.iter().skip(top).take(self.page).map(|(_, _, step)| *step);
        if let (Some(first), Some(last)) = (shown.clone().min(), shown.max()) {
            self.selected = self.selected.clamp(first, last);
        }
    }

    /// The first row shown.
    fn first_row(&self) -> usize {
        let first = self.rows.starts.get(self.selected).copied().unwrap_or(0);
        let top = self.top.unwrap_or_else(|| first.saturating_sub(self.page / 3));
        top.min(self.rows.rows.len().saturating_sub(self.page))
    }

    /// What the view shows in `height` rows of `width` columns: the timeline around the chosen
    /// step, or where it was scrolled to. Wrapped, and safe to draw.
    pub(crate) fn lines(&mut self, width: usize, height: usize) -> Vec<(Tone, String)> {
        if self.rows.width != width || self.rows.starts.len() != self.items.len() {
            // The rows are other ones: the chosen step is what stays in sight.
            (self.rows, self.top) = (Rows::new(&self.items, width), None);
        }
        self.page = height.max(1);
        let title = self.rows.starts.get(self.selected).copied();
        let rows = self.rows.rows.iter().enumerate().skip(self.first_row()).take(self.page);
        rows.map(|(at, (tone, row, _))| match row.strip_prefix("  ") {
            Some(row) if Some(at) == title => (Tone::Heading, format!("▸ {row}")),
            _ => (*tone, row.clone()),
        })
        .collect()
    }
}

/// An action that was proposed and has no result: Breacher quit first, or it is still waiting or
/// running. Whether it was approved isn't stored, so only what is known is said (D-057).
fn unfinished_item(request: &ActionRequest, at: Timestamp) -> Item {
    let mut body: Vec<String> = request.reason.iter().map(|reason| format!("why: {reason}")).collect();
    body.push(crate::audit::UNFINISHED.into());
    Item { tone: Tone::Pending, title: action_title(request, at), body }
}

fn action_title(request: &ActionRequest, at: Timestamp) -> String {
    format!("action {} · {} · {}", request.id, describe(request), crate::sessions::stamp(at))
}

/// One message as a step, if it is one worth stepping through (an action's proposal and result
/// are shown with its action record instead, or as an action that didn't finish).
fn message_item(message: &Message) -> Option<Item> {
    let at = crate::sessions::stamp(message.at);
    match &message.content {
        Content::Text { text } => Some(Item {
            tone: match message.role {
                Role::User => Tone::Plain,
                Role::Agent => Tone::Ok,
                Role::System => Tone::Dim,
                Role::Observation => Tone::Dim,
            },
            title: format!("{} · {at}", role_words(message.role)),
            body: lines_of(text),
        }),
        Content::Summary { text } => {
            Some(Item { tone: Tone::Dim, title: format!("agent · summary · {at}"), body: lines_of(text) })
        }
        Content::Plan { plan } => {
            let mut body = vec![plan.summary.clone()];
            body.extend(plan.steps.iter().map(step_words));
            Some(Item { tone: Tone::Pending, title: format!("agent · plan · {at}"), body })
        }
        Content::Reasoning { provider, .. } => Some(Item {
            tone: Tone::Dim,
            title: format!("agent · reasoning from {provider} · {at}"),
            body: vec!["(kept for the model; not shown)".into()],
        }),
        Content::Action { .. } | Content::Observation { .. } => None,
    }
}

/// One action record as a step: what was asked, the verdict and who approved it, the result,
/// the network requests and the checkpoint.
fn action_item(action: &ActionRecord) -> Item {
    let approved = approval_words(action);
    let verdict = verdict_words(&action.verdict);
    let mut body: Vec<String> = Vec::new();
    if let Some(reason) = &action.request.reason {
        body.push(format!("why: {reason}"));
    }
    body.push(format!("{verdict}{approved}"));
    if let Some(checkpoint) = &action.checkpoint {
        body.push(format!("checkpoint before it: {checkpoint}"));
    }
    if let Some(observation) = &action.observation {
        body.extend(lines_of(&result_words(observation)));
        for request in &observation.network {
            body.push(network_words(request));
        }
    }
    Item {
        tone: match &action.verdict {
            Verdict::Allow => Tone::Ok,
            Verdict::Ask(_) => Tone::Pending,
            Verdict::Deny(_) => Tone::Bad,
        },
        title: action_title(&action.request, action.at),
        body,
    }
}

fn role_words(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Agent => "agent",
        Role::System => "system",
        Role::Observation => "result",
    }
}

/// An action's description in one line: its kind and what it acts on.
fn describe(request: &ActionRequest) -> String {
    let (kind, target) = crate::ui::describe(request);
    format!("{kind} {target}")
}

/// A plan step in words.
fn step_words(step: &PlanStep) -> String {
    match step {
        PlanStep::Patch { path, expect, .. } => {
            format!("edit {path}{}", expect.as_deref().map(|e| format!(": {e}")).unwrap_or_default())
        }
        PlanStep::Exec { command, expect, .. } => {
            format!("run `{command}`{}", expect.as_deref().map(|e| format!(": {e}")).unwrap_or_default())
        }
    }
}

/// Who or what approved an action, in words (empty for a refusal).
fn approval_words(action: &ActionRecord) -> String {
    let Some(approved) = &action.approved_by else { return String::new() };
    let words = match approved {
        ApprovedBy::User => "the user".to_string(),
        ApprovedBy::Auto => "Auto".to_string(),
        ApprovedBy::Plan => "the approved plan".to_string(),
        ApprovedBy::Policy(rule) => format!("the policy ({rule})"),
        ApprovedBy::Ci => "CI".to_string(),
    };
    format!(" · approved by {words}")
}

/// The verdict in words.
fn verdict_words(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Allow => "allowed".into(),
        Verdict::Ask(reason) => format!("asked: {reason}"),
        Verdict::Deny(reason) => format!("refused: {reason}"),
    }
}

/// A network request in words.
fn network_words(request: &NetRequest) -> String {
    let result = match &request.result {
        breacher_contracts::NetResult::Allowed => "allowed".to_string(),
        breacher_contracts::NetResult::Blocked { reason } => format!("blocked: {reason}"),
    };
    format!(
        "net {}:{}{} · {result} · {} up / {} down",
        request.host,
        request.port,
        request.url.as_deref().map(|url| format!(" {url}")).unwrap_or_default(),
        request.bytes_up,
        request.bytes_down
    )
}

/// Text as lines, each one on its own.
fn lines_of(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        AccountRef, Action, ActionId, KnowledgeEntry, NetResult, Observation, Outcome, SandboxAction, SessionId,
        SessionInfo, WorkspaceInfo,
    };

    use super::*;
    use crate::app::tests::key;

    fn record() -> SessionRecord {
        let request = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "cargo test".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: Some("check it".into()),
        };
        let mut observation =
            Observation::new(ActionId::new("a1"), Outcome::Patched { diff: "-old\n+new\n".into(), hash: "h".into() });
        observation.network = vec![NetRequest {
            time: Timestamp(3),
            job: None,
            host: "crates.io".into(),
            port: 443,
            method: None,
            url: None,
            bytes_up: 1,
            bytes_down: 2,
            duration_ms: 3,
            result: NetResult::Allowed,
        }];
        SessionRecord {
            info: SessionInfo {
                id: SessionId::new("s1"),
                workspace: WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir() },
                account: AccountRef::new("anthropic", "default"),
                started_at: Timestamp(0),
                first_message: None,
                engagement: None,
            },
            messages: vec![
                Message::text(Role::User, "fix it", Timestamp(1)),
                Message::text(Role::System, "a note", Timestamp(2)),
                Message {
                    role: Role::Agent,
                    content: Content::Plan {
                        plan: breacher_contracts::Plan {
                            summary: "the fix".into(),
                            steps: vec![PlanStep::Exec {
                                id: "s1".into(),
                                command: "cargo test".into(),
                                cwd: None,
                                timeout_ms: None,
                                expect: None,
                                expect_failure: false,
                            }],
                        },
                    },
                    at: Timestamp(2),
                },
            ],
            actions: vec![ActionRecord {
                request,
                verdict: Verdict::Allow,
                approved_by: Some(ApprovedBy::Auto),
                observation: Some(observation),
                checkpoint: Some(breacher_contracts::CheckpointId::new("run-1.2")),
                at: Timestamp(3),
            }],
        }
    }

    fn lines(view: &mut ReplayView) -> Vec<String> {
        view.lines(100, 1000).into_iter().map(|(_, line)| line).collect()
    }

    #[test]
    fn the_timeline_has_messages_the_plan_and_the_action_with_its_approval_diff_and_network() {
        let mut view = ReplayView::new(record());
        // user, system, plan, action: four steps in time order.
        assert_eq!(view.len(), 4);
        let shown = lines(&mut view).join("\n");
        assert!(shown.contains("user ·"), "{shown}");
        assert!(shown.contains("fix it"));
        assert!(shown.contains("agent · plan"));
        assert!(shown.contains("run `cargo test`"), "the plan's step: {shown}");
        assert!(shown.contains("action a1"), "{shown}");
        assert!(shown.contains("approved by Auto"), "{shown}");
        assert!(shown.contains("checkpoint before it: run-1.2"), "{shown}");
        assert!(shown.contains("-old"), "the diff: {shown}");
        assert!(shown.contains("+new"));
        assert!(shown.contains("net crates.io:443"), "{shown}");
        assert!(shown.contains("why: check it"), "{shown}");
        assert!(!shown.contains("truncated"), "{shown}");
    }

    #[test]
    fn output_that_was_cut_says_so() {
        let mut record = record();
        record.actions[0].observation.as_mut().unwrap().truncated = true;
        let shown = lines(&mut ReplayView::new(record)).join("\n");
        assert!(shown.contains("(output truncated)"), "{shown}");
    }

    #[test]
    fn steps_move_and_stop_at_the_ends() {
        let mut view = ReplayView::new(record());
        assert_eq!(view.key(key(KeyCode::Char('j'))), ReplayKey::Nothing);
        assert_eq!(view.selected, 1);
        view.key(key(KeyCode::PageDown));
        assert_eq!(view.selected, 3, "stops at the last");
        view.key(key(KeyCode::Char('k')));
        assert_eq!(view.selected, 2);
        view.key(key(KeyCode::Home));
        assert_eq!(view.selected, 0);
        view.key(key(KeyCode::End));
        assert_eq!(view.selected, 3);
        assert_eq!(view.key(key(KeyCode::Esc)), ReplayKey::Close);
        assert_eq!(view.key(key(KeyCode::Char('q'))), ReplayKey::Close);
    }

    #[test]
    fn a_tall_timeline_keeps_the_chosen_step_in_view() {
        let mut view = ReplayView::new(record());
        for _ in 0..3 {
            view.key(key(KeyCode::Char('j')));
        }
        let window = view.lines(100, 2);
        assert_eq!(window.len(), 2);
        let shown = window.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("action a1"), "{shown}");
        // A short timeline shows what there is.
        assert_eq!(ReplayView::new(record()).lines(100, 0).len(), 1);
    }

    #[test]
    fn a_step_taller_than_the_screen_is_read_to_its_end() {
        let mut record = record();
        let long: Vec<String> = (1..=60).map(|n| format!("{} END{n}.", "word ".repeat(38))).collect();
        record.messages.insert(0, Message::text(Role::Agent, long.join("\n"), Timestamp(0)));
        let mut view = ReplayView::new(record);
        let mut seen = String::new();
        let mut screens = 0;
        while view.selected == 0 && screens < 100 {
            for (_, row) in view.lines(118, 22) {
                assert!(crate::ui::columns(&row) <= 118, "{row}");
                seen.push_str(&row);
            }
            view.key(key(KeyCode::Char(' ')));
            screens += 1;
        }
        for n in 1..=60 {
            assert!(seen.contains(&format!("END{n}.")), "END{n} never showed");
        }
        // Back a screen, and a step puts the chosen one in sight again.
        view.key(key(KeyCode::Char('b')));
        view.lines(118, 22);
        view.key(key(KeyCode::Home));
        assert!(view.lines(118, 22)[0].1.starts_with("▸ agent"));
        view.key(key(KeyCode::Char('j')));
        assert!(view.lines(40, 10).iter().any(|(_, row)| row.starts_with("▸ user")), "narrower: wrapped again");
    }

    #[test]
    fn a_commands_result_shows_its_exit_code_and_both_outputs() {
        let mut record = record();
        record.actions[0].observation.as_mut().unwrap().outcome =
            Outcome::Exec { exit_code: Some(0), stdout: "out".into(), stderr: "err".into() };
        let shown = lines(&mut ReplayView::new(record));
        assert!(shown.iter().any(|line| line == "    exit code 0"), "{shown:?}");
        assert!(shown.iter().any(|line| line == "    out") && shown.iter().any(|line| line == "    err"), "{shown:?}");
    }

    #[test]
    fn an_action_proposal_shows_only_when_nothing_else_tells_of_it() {
        let mut record = record();
        record.messages.push(Message {
            role: Role::Agent,
            content: Content::Action {
                request: ActionRequest {
                    id: ActionId::new("a2"),
                    action: Action::Knowledge {
                        action: breacher_contracts::KnowledgeAction::Record {
                            source: breacher_contracts::SourceId::new("mem"),
                            entry: KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] },
                        },
                    },
                    reason: None,
                },
            },
            at: Timestamp(4),
        });
        // Breacher quit before it finished: nothing says it ran, and nothing hides that it may have.
        let mut view = ReplayView::new(record.clone());
        assert_eq!(view.len(), 5);
        let shown = lines(&mut view).join("\n");
        assert!(shown.contains("action a2") && shown.contains("no result recorded"), "{shown}");
        record.actions.push(ActionRecord {
            request: ActionRequest { id: ActionId::new("a2"), ..record.actions[0].request.clone() },
            ..record.actions[0].clone()
        });
        let mut view = ReplayView::new(record);
        assert_eq!(view.len(), 5, "the proposal is shown with its action record");
        assert!(!lines(&mut view).join("\n").contains("no result recorded"));
    }
}
