//! The knowledge panel (`ctrl-k`, D-148): every source of the session, whether it was found,
//! where it lives, and whether it is on. Turning one off is session-local (the panel's own
//! rows and the shared [`Sources`](breacher_knowledge::Sources) set agree by construction: the
//! app applies each toggle to both); `[knowledge.<id>]` in `config.toml` is how a choice is
//! kept across sessions.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use breacher_contracts::{SourceId, SourceInfo, SourceStatus};

use crate::policy_view::Tone;

/// One source as the panel shows it: its status when the panel opened, where it lives, whether
/// it is on, and whether the project policy says it is never sent to the model (Stage 14).
#[derive(Debug, Clone)]
pub(crate) struct KnowledgeRow {
    pub(crate) info: SourceInfo,
    pub(crate) detail: String,
    pub(crate) enabled: bool,
    pub(crate) never_send: bool,
}

/// What a key in the panel asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KnowledgeKey {
    Nothing,
    Close,
    /// Turn `id` on or off (the new state).
    Toggle(SourceId, bool),
}

/// The panel's state.
#[derive(Debug, Default)]
pub(crate) struct KnowledgeView {
    pub(crate) rows: Vec<KnowledgeRow>,
    selected: usize,
}

impl KnowledgeView {
    pub(crate) fn new(rows: Vec<KnowledgeRow>) -> Self {
        Self { rows, selected: 0 }
    }

    /// A key while the panel is open.
    pub(crate) fn key(&mut self, key: KeyEvent) -> KnowledgeKey {
        let ctrl_k = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('k');
        match key.code {
            KeyCode::Esc => KnowledgeKey::Close,
            _ if ctrl_k => KnowledgeKey::Close,
            KeyCode::Down | KeyCode::Char('j') if !self.rows.is_empty() => {
                self.selected = (self.selected + 1) % self.rows.len();
                KnowledgeKey::Nothing
            }
            KeyCode::Up | KeyCode::Char('k') if !self.rows.is_empty() => {
                self.selected = (self.selected + self.rows.len() - 1) % self.rows.len();
                KnowledgeKey::Nothing
            }
            KeyCode::Char(' ') => match self.rows.get_mut(self.selected) {
                Some(row) => {
                    row.enabled = !row.enabled;
                    KnowledgeKey::Toggle(row.info.id.clone(), row.enabled)
                }
                None => KnowledgeKey::Nothing,
            },
            _ => KnowledgeKey::Nothing,
        }
    }

    /// What the panel shows, line by line, every string through `safe::line` by the caller.
    pub(crate) fn lines(&self) -> Vec<(Tone, String)> {
        let mut out = vec![(Tone::Heading, "Knowledge sources".into())];
        if self.rows.is_empty() {
            out.push((Tone::Dim, "No session is running yet: sources appear once one starts.".into()));
            return out;
        }
        for (index, row) in self.rows.iter().enumerate() {
            let marker = if index == self.selected { "▸" } else { " " };
            let status = match &row.info.status {
                SourceStatus::Ready => "ready".to_string(),
                SourceStatus::Missing => "not found".to_string(),
                SourceStatus::Error(why) => format!("error: {why}"),
            };
            let on = if row.enabled { "on" } else { "off" };
            let tone = if index == self.selected { Tone::Plain } else { Tone::Dim };
            out.push((tone, format!("{marker} {} ({}): {status} · {on}", row.info.name, row.info.id)));
            if row.never_send {
                out.push((
                    Tone::Bad,
                    "    never sent: the project policy keeps this source from the model (its tools aren't offered \
                     and calls to it are refused)"
                        .into(),
                ));
            }
            if !row.detail.is_empty() {
                out.push((Tone::Dim, format!("    {}", row.detail)));
            }
        }
        out.push((Tone::Dim, String::new()));
        out.push((
            Tone::Dim,
            "↑/↓ choose · space turn on/off (this session only; [knowledge.<id>] in config.toml keeps it) · esc close"
                .into(),
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::key;

    fn row(id: &str, status: SourceStatus, enabled: bool) -> KnowledgeRow {
        KnowledgeRow {
            info: SourceInfo { id: SourceId::new(id), name: format!("{id} name"), status },
            detail: format!("at {id}"),
            enabled,
            never_send: false,
        }
    }

    #[test]
    fn the_panel_lists_statuses_and_where_sources_live() {
        let view = KnowledgeView::new(vec![
            row("mem", SourceStatus::Ready, true),
            row("vault", SourceStatus::Missing, true),
            row("far", SourceStatus::Error("down".into()), false),
        ]);
        let lines: Vec<String> = view.lines().into_iter().map(|(_, l)| l).collect();
        assert!(lines.iter().any(|l| l.contains("mem name (mem): ready · on")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("at vault")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("error: down · off")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("space turn")), "{lines:#?}");
    }

    #[test]
    fn a_source_the_policy_never_sends_is_marked() {
        let mut vault = row("vault", SourceStatus::Ready, true);
        vault.never_send = true;
        let view = KnowledgeView::new(vec![vault, row("mem", SourceStatus::Ready, true)]);
        let lines: Vec<String> = view.lines().into_iter().map(|(_, l)| l).collect();
        assert!(lines.iter().any(|l| l.contains("never sent")), "{lines:#?}");
        assert_eq!(lines.iter().filter(|l| l.contains("never sent")).count(), 1, "only that source: {lines:#?}");
    }

    #[test]
    fn space_toggles_the_selected_source_and_arrows_move() {
        let mut view =
            KnowledgeView::new(vec![row("mem", SourceStatus::Ready, true), row("vault", SourceStatus::Ready, false)]);
        assert_eq!(view.key(key(KeyCode::Down)), KnowledgeKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char(' '))), KnowledgeKey::Toggle(SourceId::new("vault"), true));
        assert!(view.rows[1].enabled);
        assert_eq!(view.key(key(KeyCode::Char(' '))), KnowledgeKey::Toggle(SourceId::new("vault"), false));
        assert_eq!(view.key(key(KeyCode::Esc)), KnowledgeKey::Close);
    }

    #[test]
    fn an_empty_panel_says_so_and_toggles_nothing() {
        let mut view = KnowledgeView::default();
        assert_eq!(view.key(key(KeyCode::Char(' '))), KnowledgeKey::Nothing);
        assert!(view.lines().iter().any(|(_, l)| l.contains("No session")));
    }
}
