//! The worktree review (`ctrl-r`, Stage 13, D-150): each worktree an agent worked in, what
//! changed there, the checks of the tab working there, and the whole diff on request. Merging
//! or removing one is the user's decision, asked once more before it runs.
//!
//! No I/O here: reading and merging are effects the TUI loop carries out with
//! [`crate::worktree`], and their results come back as UI events.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::policy_view::Tone;
use crate::worktree::Worktree;

/// One worktree as the review shows it.
#[derive(Debug, Clone)]
pub(crate) struct WorktreeRow {
    pub worktree: Worktree,
    /// What changed there, one line.
    pub stat: String,
    /// The checks of the tab working there, if one is.
    pub checks: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Merge,
    Remove,
}

/// What a key in the review asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorktreeKey {
    Nothing,
    Close,
    ReadDiff(Worktree),
    Merge(Worktree),
    Remove(Worktree),
}

/// The review's state.
#[derive(Debug, Default)]
pub(crate) struct WorktreeView {
    pub(crate) rows: Vec<WorktreeRow>,
    pub(crate) selected: usize,
    /// What the last action said, and whether it worked.
    pub(crate) message: Option<(String, bool)>,
    /// A merge or remove waiting for `y`, and the worktree it was asked for: the list can change
    /// under the question.
    pub(crate) confirm: Option<(Action, Worktree)>,
    /// A diff being read: its lines, and how far down it is scrolled.
    pub(crate) diff: Option<(Vec<String>, usize)>,
}

type Lines = Vec<(Tone, String)>;

impl WorktreeView {
    /// The rows arrived (or why they couldn't).
    pub(crate) fn loaded(&mut self, result: Result<Vec<WorktreeRow>, String>) {
        match result {
            Ok(rows) => {
                let chosen = self.selected_row().map(|row| row.worktree.path.clone());
                self.rows = rows;
                let listed = |path: &std::path::Path| self.rows.iter().position(|row| row.worktree.path == path);
                self.selected = chosen
                    .and_then(|path| listed(&path))
                    .unwrap_or_else(|| self.selected.min(self.rows.len().saturating_sub(1)));
                if let Some((_, asked)) = self.confirm.take_if(|(_, asked)| listed(&asked.path).is_none()) {
                    self.message = Some((format!("{} is gone: there is nothing left to ask", asked.branch), false));
                }
            }
            Err(why) => self.message = Some((why, false)),
        }
    }

    /// A diff arrived for the worktree at `path`.
    pub(crate) fn diff_loaded(&mut self, path: &std::path::Path, result: Result<String, String>) {
        match result {
            Ok(text) => self.diff = Some((text.lines().map(str::to_string).collect(), 0)),
            Err(why) => {
                let _ = path;
                self.message = Some((why, false));
            }
        }
    }

    /// A merge or remove ended (or why it didn't); the rows are listed again after one that did.
    pub(crate) fn changed(&mut self, result: Result<String, String>) {
        self.message = Some(match result {
            Ok(said) => (said, true),
            Err(why) => (why, false),
        });
    }

    fn selected_row(&self) -> Option<&WorktreeRow> {
        self.rows.get(self.selected)
    }

    /// A key while the review is open.
    pub(crate) fn key(&mut self, key: KeyEvent) -> WorktreeKey {
        if let Some((lines, scroll)) = &mut self.diff {
            match key.code {
                KeyCode::Esc | KeyCode::Char('d') => self.diff = None,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(lines.len().saturating_sub(1)),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(20),
                KeyCode::PageDown => *scroll = (*scroll + 20).min(lines.len().saturating_sub(1)),
                _ => {}
            }
            return WorktreeKey::Nothing;
        }
        if self.confirm.is_some() {
            match key.code {
                KeyCode::Char('y') => {
                    return match self.confirm.take() {
                        Some((Action::Merge, worktree)) => WorktreeKey::Merge(worktree),
                        Some((Action::Remove, worktree)) => WorktreeKey::Remove(worktree),
                        None => WorktreeKey::Nothing,
                    };
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.confirm = None;
                    return WorktreeKey::Nothing;
                }
                _ => return WorktreeKey::Nothing,
            }
        }
        let ctrl_r = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r');
        match key.code {
            KeyCode::Esc => WorktreeKey::Close,
            _ if ctrl_r => WorktreeKey::Close,
            KeyCode::Up | KeyCode::Char('k') if !self.rows.is_empty() => {
                self.selected = (self.selected + self.rows.len() - 1) % self.rows.len();
                WorktreeKey::Nothing
            }
            KeyCode::Down | KeyCode::Char('j') if !self.rows.is_empty() => {
                self.selected = (self.selected + 1) % self.rows.len();
                WorktreeKey::Nothing
            }
            KeyCode::Char('d') => match self.selected_row() {
                Some(row) => WorktreeKey::ReadDiff(row.worktree.clone()),
                None => WorktreeKey::Nothing,
            },
            KeyCode::Char(c @ ('m' | 'x')) => {
                let action = if c == 'm' { Action::Merge } else { Action::Remove };
                self.confirm = self.selected_row().map(|row| (action, row.worktree.clone()));
                WorktreeKey::Nothing
            }
            _ => WorktreeKey::Nothing,
        }
    }

    /// What the review shows in `height` lines. What doesn't fit is cut from the list or the
    /// diff: the selected worktree, what the last action said and the question stay on screen.
    pub(crate) fn lines(&self, height: usize) -> Vec<(Tone, String)> {
        let (mut out, list, footer) = self.parts();
        let room = height.saturating_sub(out.len() + footer.len());
        // Two lines each; none is selected in a diff, which starts where it is scrolled to.
        let shown = if self.diff.is_some() { 0 } else { (2 * self.selected + 2).saturating_sub(room) };
        out.extend(list.into_iter().skip(shown).take(room));
        out.extend(footer);
        out
    }

    /// The heading, the list or the diff, and what comes below it.
    fn parts(&self) -> (Lines, Lines, Lines) {
        if let Some((lines, scroll)) = &self.diff {
            return (
                vec![(Tone::Heading, "The worktree's whole diff".into())],
                lines.iter().skip(*scroll).map(|line| (Tone::Plain, line.clone())).collect(),
                vec![(Tone::Dim, String::new()), (Tone::Dim, "j/k scroll · d or esc back".into())],
            );
        }
        let mut heading = vec![(Tone::Heading, "Worktrees (each an agent's own directory and branch)".into())];
        if self.rows.is_empty() {
            heading.push((Tone::Dim, "None (yet): they start when you pick \"Sandbox in a new worktree\".".into()));
        }
        let mut list = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            let marker = if index == self.selected { "▸" } else { " " };
            let checks = row.checks.as_ref().map(|checks| format!(" · {checks}")).unwrap_or_default();
            list.push((Tone::Plain, format!("{marker} {}: {}{checks}", row.worktree.branch, row.stat)));
            list.push((Tone::Dim, format!("    {}", row.worktree.path.display())));
        }
        let mut out = Vec::new();
        if let Some((said, ok)) = &self.message {
            out.push((Tone::Plain, String::new()));
            out.push((if *ok { Tone::Ok } else { Tone::Bad }, said.clone()));
        }
        out.push((Tone::Plain, String::new()));
        match &self.confirm {
            Some((Action::Merge, Worktree { branch, .. })) => {
                out.push((Tone::Pending, format!("Merge {branch} into the checked-out branch? y yes · n no")))
            }
            Some((Action::Remove, Worktree { branch, .. })) => out.push((
                Tone::Pending,
                format!("Remove the worktree and its branch {branch} (unmerged changes are lost)? y yes · n no"),
            )),
            None => out.push((Tone::Dim, "↑/↓ choose · d the whole diff · m merge · x remove · esc close".into())),
        }
        (heading, list, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::key;

    fn row(branch: &str) -> WorktreeRow {
        WorktreeRow {
            worktree: Worktree { branch: branch.into(), path: std::path::PathBuf::from(format!("/w/{branch}")) },
            stat: "1 file changed".into(),
            checks: None,
        }
    }

    #[test]
    fn the_list_moves_and_offers_the_diff_merge_and_remove() {
        let mut view = WorktreeView::default();
        view.loaded(Ok(vec![row("work-1"), row("work-2")]));
        assert_eq!(view.key(key(KeyCode::Down)), WorktreeKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char('d'))), WorktreeKey::ReadDiff(row("work-2").worktree));
        // Merge asks first.
        assert_eq!(view.key(key(KeyCode::Char('m'))), WorktreeKey::Nothing);
        assert_eq!(view.confirm, Some((Action::Merge, row("work-2").worktree)));
        assert!(view.lines(40).iter().any(|(_, line)| line.contains("Merge work-2 into")), "the question names it");
        assert_eq!(view.key(key(KeyCode::Char('y'))), WorktreeKey::Merge(row("work-2").worktree));
        // Remove too, and it can be turned down.
        assert_eq!(view.key(key(KeyCode::Char('x'))), WorktreeKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char('n'))), WorktreeKey::Nothing);
        assert_eq!(view.confirm, None);
        assert_eq!(view.key(key(KeyCode::Esc)), WorktreeKey::Close);
    }

    #[test]
    fn a_new_list_never_changes_what_the_question_is_about() {
        let mut view = WorktreeView::default();
        view.loaded(Ok(vec![row("work-1"), row("work-2"), row("work-3")]));
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Char('x')));
        view.loaded(Ok(vec![row("work-2"), row("work-3")]));
        assert_eq!(view.selected, 0, "the same worktree stays chosen");
        assert_eq!(view.key(key(KeyCode::Char('y'))), WorktreeKey::Remove(row("work-2").worktree));
        // Gone from the list, there is nothing to say yes to.
        view.key(key(KeyCode::Char('m')));
        view.loaded(Ok(vec![row("work-3")]));
        assert_eq!(view.confirm, None);
        assert!(view.message.as_ref().is_some_and(|(said, _)| said.contains("work-2")));
        assert_eq!(view.key(key(KeyCode::Char('y'))), WorktreeKey::Nothing);
    }

    #[test]
    fn the_selected_worktree_and_the_question_stay_on_a_small_screen() {
        let mut view = WorktreeView::default();
        view.loaded(Ok((1..=30).map(|n| row(&format!("work-{n}"))).collect()));
        view.changed(Err("it is in use".into()));
        for (selected, marked) in [(29, "▸ work-30:"), (0, "▸ work-1:"), (14, "▸ work-15:")] {
            view.selected = selected;
            view.confirm = Some((Action::Remove, row("work-1").worktree));
            let lines = view.lines(22);
            assert_eq!(lines.len(), 22);
            for part in [marked, "it is in use", "y yes · n no"] {
                assert!(lines.iter().any(|(_, line)| line.contains(part)), "{part}: {lines:?}");
            }
        }
        view.confirm = None;
        view.diff = Some((vec!["+line".into(); 100], 0));
        let lines = view.lines(22);
        assert!(lines.len() == 22 && lines[21].1.contains("esc back"), "{lines:?}");
    }

    #[test]
    fn a_diff_opens_and_scrolls() {
        let mut view = WorktreeView::default();
        view.diff_loaded(std::path::Path::new("/w"), Ok("a\nb\nc".into()));
        assert!(view.lines(40).iter().any(|(_, line)| line == "a"));
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Down));
        assert_eq!(view.diff.as_ref().unwrap().1, 2);
        assert_eq!(view.lines(40).iter().filter(|(_, l)| l == "c").count(), 1);
        view.key(key(KeyCode::Esc));
        assert!(view.diff.is_none());
    }

    #[test]
    fn a_failed_action_is_shown_and_an_empty_list_says_so() {
        let mut view = WorktreeView::default();
        view.changed(Err("can't merge: conflict".into()));
        assert_eq!(view.message, Some(("can't merge: conflict".into(), false)));
        assert!(view.lines(40).iter().any(|(_, line)| line.contains("None (yet)")));
    }
}
