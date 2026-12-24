//! The MCP servers panel (`/mcp`, D-196): the session's configured MCP servers, each with its
//! status, where it runs, and whether it is on, narrowed by a filter over their names. It shares
//! its source set with the knowledge panel (`ctrl-k`, D-148), so turning a server off here turns
//! it off there too, for this session. Connecting, disconnecting or retrying a server is the MCP
//! client's lifecycle, which this panel doesn't have yet.

use breacher_contracts::{SourceId, SourceStatus};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::policy_view::Tone;

/// One MCP server as the panel shows it: its status when the panel opened, where it runs, and
/// whether it is on.
#[derive(Debug, Clone)]
pub(crate) struct McpRow {
    pub(crate) name: String,
    pub(crate) status: Option<SourceStatus>,
    pub(crate) detail: String,
    pub(crate) enabled: bool,
}

/// What a key in the panel asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpKey {
    Nothing,
    Close,
    /// Turn the server's source on or off (the new state).
    Toggle(SourceId, bool),
}

/// The panel's state.
#[derive(Debug, Default)]
pub(crate) struct McpView {
    pub(crate) rows: Vec<McpRow>,
    /// What was typed to narrow the rows by name.
    query: String,
    selected: usize,
    /// The server whose details `enter` showed, if any.
    details: Option<String>,
    /// Whether the session has a source set to turn servers off in.
    can_toggle: bool,
}

impl McpView {
    /// The panel over `rows`, sorted by name.
    pub(crate) fn new(mut rows: Vec<McpRow>, can_toggle: bool) -> Self {
        rows.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)));
        Self { rows, can_toggle, ..Self::default() }
    }

    /// The rows the filter keeps, by their place in `rows`.
    fn shown(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| query.is_empty() || row.name.to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect()
    }

    /// A key while the panel is open. `esc` closes, the arrows move, `space` turns the chosen
    /// server on or off, `enter` shows its details, and anything else typed narrows the list
    /// (`backspace` widens it). `j`/`k` are letters here, not movement: the filter takes them.
    pub(crate) fn key(&mut self, key: KeyEvent) -> McpKey {
        match key.code {
            KeyCode::Esc => return McpKey::Close,
            KeyCode::Down => self.move_by(1),
            KeyCode::Up => self.move_by(-1),
            KeyCode::Backspace => {
                self.query.pop();
                self.changed();
            }
            KeyCode::Enter => {
                let chosen = self.shown().get(self.selected).map(|index| self.rows[*index].name.clone());
                self.details = match (chosen, self.details.take()) {
                    (Some(name), Some(shown)) if name == shown => None,
                    (name, _) => name,
                };
            }
            KeyCode::Char(' ') => {
                let Some(index) = self.shown().get(self.selected).copied() else { return McpKey::Nothing };
                if !self.can_toggle {
                    return McpKey::Nothing;
                }
                let row = &mut self.rows[index];
                row.enabled = !row.enabled;
                return McpKey::Toggle(SourceId::new(row.name.as_str()), row.enabled);
            }
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.query.push(c);
                self.changed();
            }
            _ => {}
        }
        McpKey::Nothing
    }

    /// Pasted text goes into the filter.
    pub(crate) fn paste(&mut self, text: &str) {
        self.query.push_str(text);
        self.changed();
    }

    /// Up or down among the rows shown, wrapping.
    fn move_by(&mut self, step: isize) {
        let count = self.shown().len();
        if count == 0 {
            return;
        }
        let count = count as isize;
        self.selected = (self.selected as isize + step).rem_euclid(count) as usize;
        self.details = None;
    }

    /// The filter changed: the selection starts again at the top and the details close.
    fn changed(&mut self) {
        self.selected = 0;
        self.details = None;
    }

    /// What the panel shows, line by line, every string through `safe::line` by the caller.
    pub(crate) fn lines(&self) -> Vec<(Tone, String)> {
        let mut out = vec![(Tone::Heading, "MCP servers".into())];
        if self.rows.is_empty() {
            out.push((
                Tone::Dim,
                "No MCP servers are configured: add [mcp.<name>] to config.toml with a command and its args, or a url."
                    .into(),
            ));
            out.push((Tone::Dim, "esc close".into()));
            return out;
        }
        if !self.query.is_empty() {
            out.push((Tone::Dim, format!("filter: {}", self.query)));
        }
        let shown = self.shown();
        if shown.is_empty() {
            out.push((Tone::Dim, format!("No MCP server matches \"{}\": backspace widens the search.", self.query)));
        }
        for (place, index) in shown.iter().enumerate() {
            let row = &self.rows[*index];
            let (mark, tone) = marker(row);
            let pointer = if place == self.selected { "▸" } else { " " };
            let status = status_text(row.status.as_ref());
            let on = if row.enabled { "on" } else { "off" };
            out.push((tone, format!("{pointer} {mark} {} · {status} · {on}", row.name)));
            if self.details.as_deref() == Some(row.name.as_str()) {
                let runs = if row.detail.is_empty() { "not reported" } else { row.detail.as_str() };
                out.push((Tone::Dim, format!("    runs: {runs}")));
                out.push((Tone::Dim, format!("    status: {status} · {on} for this session")));
            }
        }
        out.push((Tone::Dim, String::new()));
        if self.can_toggle {
            out.push((
                Tone::Dim,
                "type to filter · ↑/↓ choose · space on/off (this session only) · enter details · esc close".into(),
            ));
        } else {
            out.push((
                Tone::Dim,
                "type to filter · ↑/↓ choose · enter details · esc close · no knowledge source set is running this \
                 session, so space can't turn a server off"
                    .into(),
            ));
        }
        out
    }
}

/// The status marker and its tone: `●` ready, `○` missing or off, `✗` error.
fn marker(row: &McpRow) -> (&'static str, Tone) {
    match (&row.status, row.enabled) {
        (_, false) => ("○", Tone::Dim),
        (Some(SourceStatus::Ready), true) => ("●", Tone::Ok),
        (Some(SourceStatus::Error(_)), true) => ("✗", Tone::Bad),
        _ => ("○", Tone::Dim),
    }
}

/// A server's status in words.
fn status_text(status: Option<&SourceStatus>) -> String {
    match status {
        Some(SourceStatus::Ready) => "ready".into(),
        Some(SourceStatus::Missing) => "not found".into(),
        Some(SourceStatus::Error(why)) => format!("error: {why}"),
        None => "not started".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::key;

    fn row(name: &str, status: SourceStatus, enabled: bool) -> McpRow {
        McpRow { name: name.into(), status: Some(status), detail: format!("runs {name}"), enabled }
    }

    fn lines(view: &McpView) -> Vec<String> {
        view.lines().into_iter().map(|(_, line)| line).collect()
    }

    #[test]
    fn servers_are_listed_by_name_with_their_statuses() {
        let view = McpView::new(
            vec![
                row("zeta", SourceStatus::Ready, true),
                row("alpha", SourceStatus::Error("refused".into()), true),
                row("mid", SourceStatus::Missing, true),
                row("off", SourceStatus::Ready, false),
            ],
            true,
        );
        let shown = lines(&view);
        for part in
            ["● zeta · ready · on", "✗ alpha · error: refused · on", "○ mid · not found · on", "○ off · ready · off"]
        {
            assert!(shown.iter().any(|line| line.contains(part)), "missing {part:?}: {shown:#?}");
        }
        let at = |name: &str| shown.iter().position(|line| line.contains(name)).unwrap();
        assert!(at("alpha") < at("mid") && at("mid") < at("off") && at("off") < at("zeta"), "sorted: {shown:#?}");
    }

    #[test]
    fn typing_narrows_by_name_and_backspace_widens() {
        let mut view = McpView::new(
            vec![
                row("github", SourceStatus::Ready, true),
                row("gitlab", SourceStatus::Ready, true),
                row("docs", SourceStatus::Ready, true),
            ],
            true,
        );
        for c in "git".chars() {
            assert_eq!(view.key(key(KeyCode::Char(c))), McpKey::Nothing);
        }
        let shown = lines(&view);
        assert!(shown.iter().any(|line| line.contains("github")), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("gitlab")), "{shown:#?}");
        assert!(!shown.iter().any(|line| line.contains("docs")), "{shown:#?}");
        for c in "lab".chars() {
            view.key(key(KeyCode::Char(c)));
        }
        assert!(lines(&view).iter().any(|line| line.contains("filter: gitlab")), "{:#?}", lines(&view));
        // The selection is among the rows shown: space acts on gitlab alone.
        assert_eq!(view.key(key(KeyCode::Char(' '))), McpKey::Toggle(SourceId::new("gitlab"), false));
        for _ in 0.."gitlab".len() {
            view.key(key(KeyCode::Backspace));
        }
        let shown = lines(&view);
        assert!(shown.iter().any(|line| line.contains("github")), "all back: {shown:#?}");
        assert!(shown.iter().any(|line| line.contains("docs")), "all back: {shown:#?}");
        // Nothing matching says so.
        for c in "zzz".chars() {
            view.key(key(KeyCode::Char(c)));
        }
        assert!(lines(&view).iter().any(|line| line.contains("No MCP server matches")), "{:#?}", lines(&view));
    }

    #[test]
    fn arrows_move_the_selection_and_space_toggles_it() {
        let mut view =
            McpView::new(vec![row("a", SourceStatus::Ready, true), row("b", SourceStatus::Ready, false)], true);
        assert_eq!(view.key(key(KeyCode::Down)), McpKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char(' '))), McpKey::Toggle(SourceId::new("b"), true));
        assert!(view.rows[1].enabled);
        assert_eq!(view.key(key(KeyCode::Down)), McpKey::Nothing, "wraps to the top");
        assert_eq!(view.key(key(KeyCode::Char(' '))), McpKey::Toggle(SourceId::new("a"), false));
        assert_eq!(view.key(key(KeyCode::Up)), McpKey::Nothing, "wraps to the bottom");
        assert_eq!(view.key(key(KeyCode::Esc)), McpKey::Close);
    }

    #[test]
    fn j_and_k_are_letters_once_a_filter_is_typed() {
        let mut view =
            McpView::new(vec![row("jira", SourceStatus::Ready, true), row("kafka", SourceStatus::Ready, true)], true);
        for c in "jira".chars() {
            view.key(key(KeyCode::Char(c)));
        }
        let shown = lines(&view);
        assert!(shown.iter().any(|line| line.contains("filter: jira")), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("jira")), "{shown:#?}");
        assert!(!shown.iter().any(|line| line.contains("kafka")), "{shown:#?}");
    }

    #[test]
    fn without_a_source_set_space_changes_nothing_and_says_so() {
        let mut view = McpView::new(vec![row("a", SourceStatus::Ready, true)], false);
        assert_eq!(view.key(key(KeyCode::Char(' '))), McpKey::Nothing);
        assert!(view.rows[0].enabled, "the row stays as it was");
        assert!(lines(&view).iter().any(|line| line.contains("space can't turn a server off")), "{:#?}", lines(&view));
    }

    #[test]
    fn enter_shows_the_focused_servers_details_and_moving_closes_them() {
        let mut view = McpView::new(
            vec![
                McpRow {
                    name: "github".into(),
                    status: Some(SourceStatus::Error("refused".into())),
                    detail: "npx github-server — on the host".into(),
                    enabled: true,
                },
                row("docs", SourceStatus::Ready, true),
            ],
            true,
        );
        // Sorted, docs is first; the second row is github.
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Enter));
        let shown = lines(&view);
        assert!(shown.iter().any(|line| line.contains("runs: npx github-server — on the host")), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("status: error: refused · on for this session")), "{shown:#?}");
        view.key(key(KeyCode::Down));
        assert!(!lines(&view).iter().any(|line| line.contains("runs:")), "moving closes them");
        view.key(key(KeyCode::Enter));
        assert!(lines(&view).iter().any(|line| line.contains("runs: runs docs")), "{:#?}", lines(&view));
    }

    #[test]
    fn an_empty_panel_says_how_to_add_a_server() {
        let view = McpView::default();
        let shown = lines(&view);
        assert!(shown.iter().any(|line| line.contains("[mcp.<name>]")), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("config.toml")), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("url")), "{shown:#?}");
    }
}
