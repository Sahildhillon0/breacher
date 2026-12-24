//! The transcript (D-164): the conversation, each action as one line where it happened with its
//! output under it while expanded (`ctrl+o`), and job ends, wake-ups, plans and checks as lines of
//! their own. Everything drawn is safe.
//!
//! Every key, streamed word and tick is a frame, and a session can be any length: so a frame wraps
//! only what changed or came on screen, and takes the rest from what the last ones [`Kept`].

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{LABEL, Theme, activity_line, happening_line, output_of, safe_rows, wrap_at};
use crate::app::{App, Speaker};
use crate::safe;

/// Which text a conversation entry holds: where it is in memory, and its length. An entry never
/// changes once it is in the conversation, and reading them all again would cost what this saves.
type TextId = (usize, usize);

fn text_id(text: &str) -> TextId {
    (text.as_ptr() as usize, text.len())
}

/// What a frame worked out that the next one can use.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    /// What everything here was made for: the columns of the text, and whether it has colour.
    made_for: (usize, bool),
    /// Each conversation entry's text, and the rows it takes.
    counts: Vec<(TextId, usize)>,
    /// The rows of the entries that were on screen.
    entries: HashMap<usize, Vec<String>>,
    /// The output of each expanded action.
    outputs: BTreeMap<usize, Vec<Line<'static>>>,
    answer: Growing,
    reasoning: Growing,
}

impl Kept {
    /// The action got a result: its output is made again.
    pub(crate) fn forget_output(&mut self, action: usize) {
        self.outputs.remove(&action);
    }

    /// How many rows the conversation entry `at` takes. Asked in order, from the first entry on.
    fn count(&mut self, at: usize, text: &str) -> usize {
        let id = text_id(text);
        if let Some((_, rows)) = self.counts.get(at).filter(|(known, _)| *known == id) {
            return *rows;
        }
        self.counts.truncate(at);
        self.entries.remove(&at);
        let rows = wrap_at(&safe::lines(text).join("\n"), self.made_for.0).len();
        self.counts.push((id, rows));
        rows
    }

    /// Where everything goes, in the order it happened.
    fn lay_out(&mut self, app: &App, queued: &[Vec<String>], thinking: bool, theme: Theme) -> Layout {
        let width = self.made_for.0;
        let mut layout = Layout::default();
        let (mut actions, mut happenings) = (0, 0);
        for message in 0..=app.conversation.len() {
            // What happened before this entry, in order.
            loop {
                if let Some((at, _)) = app.happenings.get(happenings) {
                    if at.message <= message && at.action <= actions {
                        layout.push(Part::Happening(happenings), 1);
                        happenings += 1;
                        continue;
                    }
                }
                let Some(activity) = app.activity.get(actions).filter(|activity| activity.at <= message) else { break };
                layout.push(Part::Action(actions), 1);
                if app.expanded.contains(&actions) {
                    let output = self.outputs.entry(actions).or_insert_with(|| output_of(activity, theme, width));
                    layout.push(Part::Output(actions), output.len());
                }
                actions += 1;
            }
            if let Some(entry) = app.conversation.get(message) {
                layout.message(Part::Message(message), self.count(message, &entry.text));
            }
        }
        self.counts.truncate(app.conversation.len());
        self.outputs.retain(|action, _| app.expanded.contains(action));
        if let Some(text) = app.streaming.as_ref().filter(|text| !text.trim().is_empty()) {
            self.answer.wrap(text, "▌", width);
            layout.message(Part::Answer, self.answer.rows.len());
        }
        for (n, rows) in queued.iter().enumerate() {
            layout.message(Part::Queued(n), rows.len());
        }
        // Waiting on the model: a collapsed line under the chat, dimmed, its dots moving with the
        // spinner and the seconds counting from the turn's start (D-197). The first answer text,
        // an approval or the turn's end takes it away. Expanded (`ctrl+x`, or a click on it,
        // D-198), the reasoning streamed so far is shown under it.
        if thinking {
            layout.push(Part::Thinking, 1);
            if app.thinking_open && app.reasoning.trim().is_empty() {
                layout.push(Part::NoReasoning, 1);
            } else if app.thinking_open {
                self.reasoning.wrap(&app.reasoning, "", width);
                layout.push(Part::Reasoning, self.reasoning.rows.len());
            }
        }
        layout
    }
}

/// Text that grows at its end as it streams: its finished lines are wrapped once, only the line
/// being written is wrapped again.
#[derive(Debug, Default)]
struct Growing {
    width: usize,
    /// The finished lines, as they were wrapped into the first `finished` rows.
    text: String,
    finished: usize,
    rows: Vec<String>,
}

impl Growing {
    /// Wraps `text` followed by `end`.
    fn wrap(&mut self, text: &str, end: &str, width: usize) {
        if self.width != width || !text.starts_with(&self.text) {
            *self = Self { width, ..Self::default() };
        }
        self.rows.truncate(self.finished);
        let lines = text.rfind('\n').map_or(0, |at| at + 1);
        if lines > self.text.len() {
            // Without the last line break, which ends a line and doesn't start one.
            self.rows.extend(safe_rows(&text[self.text.len()..lines - 1], width));
            self.finished = self.rows.len();
            self.text.push_str(&text[self.text.len()..lines]);
        }
        self.rows.extend(safe_rows(&format!("{}{end}", &text[lines..]), width));
    }
}

/// A piece of the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Blank,
    Happening(usize),
    Action(usize),
    Output(usize),
    Message(usize),
    Answer,
    Queued(usize),
    Thinking,
    NoReasoning,
    Reasoning,
}

/// The transcript's pieces from top to bottom, each with the row it starts on.
#[derive(Debug, Default)]
struct Layout {
    parts: Vec<(usize, Part)>,
    rows: usize,
}

impl Layout {
    fn push(&mut self, part: Part, rows: usize) {
        if rows > 0 {
            self.parts.push((self.rows, part));
            self.rows += rows;
        }
    }

    /// A conversation entry, set apart by blank lines.
    fn message(&mut self, part: Part, rows: usize) {
        if self.parts.last().is_some_and(|(_, last)| *last != Part::Blank) {
            self.push(Part::Blank, 1);
        }
        self.push(part, rows);
        self.push(Part::Blank, 1);
    }

    /// Looked for from the end, where it usually is.
    fn row_of(&self, part: Part) -> Option<usize> {
        self.parts.iter().rev().find(|(_, here)| *here == part).map(|(at, _)| *at)
    }

    /// The pieces that have a row in `top..end`.
    fn between(&self, top: usize, end: usize) -> impl Iterator<Item = (usize, Part)> {
        let first = self.parts.partition_point(|(at, _)| *at <= top).saturating_sub(1);
        self.parts[first..].iter().copied().take_while(move |(at, _)| *at < end)
    }
}

pub(super) fn draw_transcript(frame: &mut Frame, app: &mut App, theme: Theme, area: Rect) {
    let width = usize::from(area.width).max(1);
    let text_width = width.saturating_sub(LABEL).max(1);
    let mut kept = std::mem::take(&mut app.kept);
    if kept.made_for != (text_width, theme.color) {
        kept = Kept { made_for: (text_width, theme.color), ..Kept::default() };
    }
    let thinking = app.thinking_line(Instant::now()).map(|text| Line::styled(text, theme.dim()));
    let queued: Vec<Vec<String>> =
        app.queued.iter().map(|text| safe_rows(&format!("{text} (queued)"), text_width)).collect();
    let layout = kept.lay_out(app, &queued, thinking.is_some(), theme);

    let height = usize::from(area.height);
    let max_back = layout.rows.saturating_sub(height);
    // Reading history while the agent writes: what was read stays put instead of sliding up
    // with every new line.
    let grew = layout.rows.saturating_sub(app.seen_lines);
    if app.scroll_back > 0 && grew > 0 {
        app.scroll_back = app.scroll_back.saturating_add(grew);
    }
    app.seen_lines = layout.rows;
    // A newly chosen or expanded action's line is scrolled into view, once.
    let chosen = app.selected();
    if std::mem::take(&mut app.reveal) {
        if let Some(row) = chosen.and_then(|action| layout.row_of(Part::Action(action))) {
            let top = max_back - app.scroll_back.min(max_back);
            if row < top || row >= top + height {
                app.scroll_back = max_back - row.min(max_back);
            }
        }
    }
    app.scroll_back = app.scroll_back.min(max_back);
    let top = max_back - app.scroll_back;

    let marked = app.selected_explicitly();
    let mut visible: Vec<Line> = Vec::with_capacity(height);
    let mut on_screen = HashMap::new();
    for (at, part) in layout.between(top, top + height) {
        let shown = top.saturating_sub(at)..(top + height).saturating_sub(at);
        match part {
            Part::Blank => visible.push(Line::default()),
            Part::Happening(n) => visible.push(happening_line(&app.happenings[n].1, theme, width)),
            Part::Action(n) => {
                let line = activity_line(&app.activity[n], theme, width);
                visible.push(if marked && chosen == Some(n) {
                    line.patch_style(Style::new().add_modifier(Modifier::REVERSED))
                } else {
                    line
                });
            }
            Part::Output(n) => visible.extend(within(&kept.outputs[&n], &shown).cloned()),
            Part::Message(n) => {
                let entry = &app.conversation[n];
                let rows = kept.entries.remove(&n).unwrap_or_else(|| safe_rows(&entry.text, text_width));
                visible.extend(message_lines(entry.speaker, &rows, &shown, false, theme));
                on_screen.insert(n, rows);
            }
            Part::Answer => visible.extend(message_lines(Speaker::Agent, &kept.answer.rows, &shown, false, theme)),
            Part::Queued(n) => visible.extend(message_lines(Speaker::User, &queued[n], &shown, true, theme)),
            Part::Thinking => visible.extend(thinking.clone()),
            // Some models never send it, or send it encrypted: say so, not an empty fold (D-204).
            Part::NoReasoning => {
                visible.push(Line::styled("  no readable reasoning from this model so far", theme.dim()));
            }
            Part::Reasoning => {
                visible.extend(within(&kept.reasoning.rows, &shown).map(|row| Line::styled(row.clone(), theme.dim())));
            }
        }
    }
    kept.entries = on_screen;
    app.kept = kept;

    // Where the thinking line is on screen, for a click on it (D-198). Reasoning longer than the
    // screen would push it off the top: it stays on the first row instead (D-204).
    let thinking_at = thinking.as_ref().and_then(|_| layout.row_of(Part::Thinking));
    app.thinking_row = thinking_at
        .map(|at| at.saturating_sub(top))
        .filter(|row| *row < height)
        .and_then(|row| u16::try_from(row).ok())
        .map(|row| area.y + row);
    if thinking_at.is_some_and(|at| at < top) {
        if let (Some(line), Some(first)) = (thinking, visible.first_mut()) {
            *first = line;
        }
    }
    frame.render_widget(Paragraph::new(visible), area);
}

/// The rows of `all` in `shown`, as far as there are any.
fn within<'a, T>(all: &'a [T], shown: &std::ops::Range<usize>) -> impl Iterator<Item = &'a T> {
    all.iter().take(shown.end).skip(shown.start)
}

/// The rows in `shown` of a conversation entry, its speaker in the label column of the first.
fn message_lines(
    speaker: Speaker,
    rows: &[String],
    shown: &std::ops::Range<usize>,
    waiting: bool,
    theme: Theme,
) -> impl Iterator<Item = Line<'static>> {
    let (label, style) = match speaker {
        Speaker::User if waiting => ("you", theme.dim()),
        Speaker::User => ("you", Style::new()),
        Speaker::Agent => ("breacher", theme.accent()),
        Speaker::System => ("note", theme.dim()),
        Speaker::Error => ("error", theme.bad()),
    };
    let first = shown.start;
    within(rows, shown).enumerate().map(move |(n, row)| {
        let label = if first + n == 0 { label } else { "" };
        Line::from(vec![
            Span::styled(format!("{label:<LABEL$}"), style.add_modifier(Modifier::BOLD)),
            Span::styled(row.clone(), style),
        ])
    })
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        Action, ActionId, ActionRequest, Event, JobId, Message, Observation, Outcome, Role, SandboxAction, Timestamp,
        TurnId,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    use super::super::tests::WRAPPED;
    use super::*;

    fn turn() -> TurnId {
        TurnId::new("t")
    }

    fn say(app: &mut App, role: Role, text: &str) {
        app.apply(Event::Message { turn: turn(), message: Message::text(role, text, Timestamp(0)) });
    }

    fn drawn(app: &mut App, theme: Theme, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, app, theme, frame.area())).unwrap();
        terminal.backend().buffer().clone()
    }

    /// The whole transcript, wrapped from the start and with nothing kept, and where the thinking
    /// line is: what every frame did before.
    fn whole(app: &App, theme: Theme, width: usize) -> (Vec<Line<'static>>, Option<usize>) {
        fn message(lines: &mut Vec<Line<'static>>, speaker: Speaker, text: &str, waiting: bool, look: (Theme, usize)) {
            if lines.last().is_some_and(|line| line.width() > 0) {
                lines.push(Line::default());
            }
            let rows = safe_rows(text, look.1);
            lines.extend(message_lines(speaker, &rows, &(0..rows.len()), waiting, look.0));
            lines.push(Line::default());
        }
        let look = (theme, width.saturating_sub(LABEL).max(1));
        let mut lines: Vec<Line<'static>> = Vec::new();
        let (mut actions, mut happenings) = (0, 0);
        for n in 0..=app.conversation.len() {
            loop {
                if let Some((at, happening)) = app.happenings.get(happenings) {
                    if at.message <= n && at.action <= actions {
                        lines.push(happening_line(happening, theme, width));
                        happenings += 1;
                        continue;
                    }
                }
                let Some(activity) = app.activity.get(actions).filter(|activity| activity.at <= n) else { break };
                let line = activity_line(activity, theme, width);
                let marked = app.selected_explicitly() && app.selected() == Some(actions);
                let style = if marked { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
                lines.push(line.patch_style(style));
                if app.expanded.contains(&actions) {
                    lines.extend(output_of(activity, theme, look.1));
                }
                actions += 1;
            }
            if let Some(entry) = app.conversation.get(n) {
                message(&mut lines, entry.speaker, &entry.text, false, look);
            }
        }
        if let Some(text) = app.streaming.as_ref().filter(|text| !text.trim().is_empty()) {
            message(&mut lines, Speaker::Agent, &format!("{text}▌"), false, look);
        }
        for text in &app.queued {
            message(&mut lines, Speaker::User, &format!("{text} (queued)"), true, look);
        }
        let thinking = app.thinking_line(Instant::now()).map(|text| {
            lines.push(Line::styled(text, theme.dim()));
            let at = lines.len() - 1;
            if app.thinking_open && app.reasoning.trim().is_empty() {
                lines.push(Line::styled("  no readable reasoning from this model so far", theme.dim()));
            } else if app.thinking_open {
                lines.extend(safe_rows(&app.reasoning, look.1).into_iter().map(|row| Line::styled(row, theme.dim())));
            }
            at
        });
        (lines, thinking)
    }

    /// Draws `app` and checks the picture, the scrolling and the thinking line's row against a
    /// transcript wrapped from the start.
    fn check(app: &mut App, theme: Theme, width: u16, height: u16, step: usize) {
        // The seconds it counts are not what is checked: they stay at 0.
        if app.turn_started.is_some() {
            app.turn_started = Some(Instant::now());
        }
        let (lines, thinking) = whole(app, theme, usize::from(width));
        let shown = drawn(app, theme, width, height);
        assert_eq!(app.seen_lines, lines.len(), "step {step}: the rows");
        let height_rows = usize::from(height);
        let most = lines.len().saturating_sub(height_rows);
        assert!(app.scroll_back <= most, "step {step}");
        let top = most - app.scroll_back;
        let mut visible: Vec<Line> = lines[top..].iter().take(height_rows).cloned().collect();
        if let Some(at) = thinking.filter(|at| *at < top) {
            visible[0] = lines[at].clone();
        }
        let row = thinking.map(|at| at.saturating_sub(top)).filter(|row| *row < height_rows);
        assert_eq!(app.thinking_row.map(usize::from), row, "step {step}: the thinking line");
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| frame.render_widget(Paragraph::new(visible), frame.area())).unwrap();
        assert_eq!(&shown, terminal.backend().buffer(), "step {step}: the picture");
    }

    #[test]
    fn what_is_kept_never_shows_in_the_picture() {
        const TEXTS: [&str; 9] = [
            "a few words",
            "    fn main() {\n        body();\n    }\n",
            "a paragraph that is longer than the screen is wide, so it takes a few rows whatever the width is",
            "你好 世界 你好 世界 你好 世界 👩‍👩‍👧‍👦 你好 世界",
            "one\r\ntwo\rthree\r",
            "\u{1b}[2J \u{202e}evil",
            "\n\n",
            " ",
            "averyveryveryveryveryveryveryveryveryveryveryverylongword",
        ];
        let mut seed = 7_usize;
        let mut pick = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut app = App::new(true);
        let (mut width, mut height, mut color) = (60, 12, true);
        let mut started = 0;
        for step in 0..3_000 {
            let text = TEXTS[pick(TEXTS.len())];
            match pick(22) {
                0 => say(&mut app, Role::User, text),
                1 => say(&mut app, Role::Agent, text),
                2 => app.note(text),
                3 => app.apply(Event::TurnStarted { turn: turn() }),
                4 if pick(3) == 0 => app.apply(Event::TurnDone { turn: turn() }),
                5..=8 => app.apply(Event::TextDelta { turn: turn(), text: text.into() }),
                9 | 10 => app.apply(Event::ReasoningDelta { turn: turn(), text: text.into() }),
                11 | 12 => {
                    started += 1;
                    let action =
                        SandboxAction::Exec { command: text.into(), cwd: None, timeout_ms: None, background: false };
                    let id = ActionId::new(format!("a{started}"));
                    let request = ActionRequest { id, action: Action::Sandbox { action }, reason: Some(text.into()) };
                    app.apply(Event::ActionProposed { turn: turn(), request });
                }
                13 | 14 if started > 0 => {
                    let outcome = Outcome::Exec { exit_code: Some(0), stdout: text.repeat(3), stderr: text.into() };
                    let id = ActionId::new(format!("a{}", 1 + pick(started)));
                    app.apply(Event::ActionFinished { turn: turn(), observation: Observation::new(id, outcome) });
                }
                15 => app.apply(Event::WakeUp { turn: turn(), jobs: vec![JobId::new("j1")] }),
                16 => {
                    let action = pick(app.activity.len().max(1));
                    if !app.expanded.remove(&action) && action < app.activity.len() {
                        app.expanded.insert(action);
                    }
                    app.reveal = true;
                }
                17 => app.wheel(pick(3) > 0),
                18 => app.fold_thinking(),
                19 => (width, height) = ([1, 7, 30, 60, 100][pick(5)], [1, 5, 12, 30][pick(4)]),
                20 => match pick(4) {
                    0 => color = !color,
                    1 => app.queued.push_back(text.into()),
                    2 => app.queued.clear(),
                    _ if pick(12) == 0 => {
                        app.start_over();
                        started = 0;
                    }
                    _ => app.streaming = Some(text.into()),
                },
                _ => {}
            }
            check(&mut app, Theme { color }, width, height, step);
        }
    }

    /// Counted, not timed: a frame reads the text that changed, not the session.
    #[test]
    fn a_frame_wraps_only_what_changed() {
        let theme = Theme { color: false };
        let mut app = App::new(false);
        let text = "Breacher reads the file and changes one line. ".repeat(20);
        for _ in 0..1_000 {
            say(&mut app, Role::User, &text);
        }
        let wrapped = |app: &mut App| {
            WRAPPED.set(0);
            drawn(app, theme, 100, 30);
            WRAPPED.get()
        };
        assert!(wrapped(&mut app) >= 1_000 * text.len(), "the first frame needs them all");
        assert_eq!(wrapped(&mut app), 0, "nothing changed");
        say(&mut app, Role::User, &text);
        assert!(wrapped(&mut app) <= 2 * text.len(), "only the new one");
        app.wheel(true);
        assert!(wrapped(&mut app) <= text.len(), "only what came on screen");
        app.wheel(false);

        app.apply(Event::TurnStarted { turn: turn() });
        for _ in 0..100 {
            app.apply(Event::TextDelta { turn: turn(), text: "a line of the answer\n".into() });
        }
        wrapped(&mut app);
        app.apply(Event::TextDelta { turn: turn(), text: "more".into() });
        assert!(wrapped(&mut app) < 20, "only the line being written");
    }

    /// The next session's entries may be the same length, and even in the same memory.
    #[test]
    fn another_session_is_not_drawn_with_what_was_kept_of_the_last() {
        let theme = Theme { color: false };
        let mut app = App::new(false);
        for text in ["first", "other", "third"] {
            say(&mut app, Role::User, text);
            let shown = drawn(&mut app, theme, 40, 5);
            assert_eq!((6..11).map(|x| shown[(x, 0)].symbol()).collect::<String>(), text);
            app.start_over();
        }
    }
}
