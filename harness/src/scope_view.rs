//! The scope screen (`/scope`, Stage 19, #21): the current engagement's rules of engagement,
//! shown read-only. Tightening the scope, overriding it and enforcing it are handled elsewhere;
//! this only surfaces what the engagement already sets, so the user can see it at a glance.

use breacher_contracts::Engagement;

/// The scope screen's state: whether it is open, and how far it is scrolled.
#[derive(Debug, Default)]
pub(crate) struct ScopeView {
    pub(crate) open: bool,
    /// Rows scrolled down (`pgup`/`pgdn`), when the scope is too long for the screen.
    pub(crate) scroll: usize,
}

/// The status bar's scope part: `scope: N hosts`, counted from the engagement's in-scope rules, or
/// `None` when there is no engagement or nothing is in scope (so nothing is shown).
pub(crate) fn status(engagement: Option<&Engagement>) -> Option<String> {
    match engagement?.scope.in_scope.len() {
        0 => None,
        1 => Some("scope: 1 host".into()),
        n => Some(format!("scope: {n} hosts")),
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        Category, Engagement, EngagementId, EngagementKind, Scope, ScopeRule, Timestamp, ToolkitPreset, ToolkitProfile,
        WorkspaceInfo,
    };

    use super::status;

    fn engagement(in_scope: Vec<ScopeRule>) -> Engagement {
        Engagement {
            id: EngagementId::new("e1"),
            toolkit: ToolkitProfile::preset(ToolkitPreset::Bounty),
            kind: EngagementKind::Ctf { category: Category::Web },
            title: "t".into(),
            workspace: WorkspaceInfo { name: "w".into(), root: "/w".into() },
            targets: Vec::new(),
            scope: Scope { in_scope, ..Scope::empty() },
            flag_format: None,
            created_at: Timestamp(0),
        }
    }

    fn rule(host: &str) -> ScopeRule {
        ScopeRule { host: host.into(), ports: None, path_prefix: None }
    }

    #[test]
    fn the_status_counts_the_in_scope_rules_and_is_none_without_any() {
        assert_eq!(status(None), None);
        assert_eq!(status(Some(&engagement(Vec::new()))), None);
        assert_eq!(status(Some(&engagement(vec![rule("a.com")]))).as_deref(), Some("scope: 1 host"));
        assert_eq!(
            status(Some(&engagement(vec![rule("a.com"), rule("b.com"), rule("c.com")]))).as_deref(),
            Some("scope: 3 hosts")
        );
    }
}
