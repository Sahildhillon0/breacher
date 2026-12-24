//! Several knowledge sets behind the one contract: what each lists is listed together, and a
//! call, a record or an index goes to the set that owns the source it names.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Primer, PrimerSection, SourceId, SourceInfo,
    ToolSpec, WorkspaceInfo,
};

/// Knowledge sets used as one, with sources the user turned off for this session (the
/// `ctrl-k` panel, D-148): a disabled source keeps its place in [`sources`](Knowledge::sources)
/// so it can be seen and turned back on, but offers no tools, primes nothing, and refuses
/// calls, records and indexing as unavailable.
pub struct Sources {
    parts: Vec<Arc<dyn Knowledge>>,
    disabled: Mutex<HashSet<SourceId>>,
}

impl Sources {
    /// The sets, in the order their sources are listed.
    #[must_use]
    pub fn new(parts: Vec<Arc<dyn Knowledge>>) -> Self {
        Self { parts, disabled: Mutex::new(HashSet::new()) }
    }

    /// Turns a source on or off for this session.
    pub fn set_enabled(&self, source: &SourceId, enabled: bool) {
        if let Ok(mut disabled) = self.disabled.lock() {
            if enabled {
                disabled.remove(source);
            } else {
                disabled.insert(source.clone());
            }
        }
    }

    /// Whether a source is on (every source starts on, unless configured off).
    #[must_use]
    pub fn is_enabled(&self, source: &SourceId) -> bool {
        self.disabled.lock().is_ok_and(|disabled| !disabled.contains(source))
    }

    /// Whether a set has at least one source turned on.
    async fn any_enabled(&self, part: &dyn Knowledge) -> bool {
        part.sources().await.iter().any(|info| self.is_enabled(&info.id))
    }

    fn refused(&self, source: &SourceId) -> Result<(), KnowledgeError> {
        if self.is_enabled(source) { Ok(()) } else { Err(KnowledgeError::SourceUnavailable(source.clone())) }
    }

    async fn owner(&self, source: &SourceId) -> Result<&dyn Knowledge, KnowledgeError> {
        for part in &self.parts {
            if part.sources().await.iter().any(|known| known.id == *source) {
                return Ok(part.as_ref());
            }
        }
        Err(KnowledgeError::SourceUnavailable(source.clone()))
    }
}

/// One primer of what each source gave: one that failed costs only its own sections, and leaves a
/// line in their place so the agent doesn't take the source for empty. An error only when nothing
/// else was gathered.
pub(crate) fn primed(
    parts: Vec<(SourceId, Result<Vec<PrimerSection>, KnowledgeError>)>,
) -> Result<Primer, KnowledgeError> {
    let mut sections = Vec::new();
    let mut failed = Vec::new();
    for (source, part) in parts {
        match part {
            Ok(some) => sections.extend(some),
            Err(err) => {
                let title = format!("Not loaded: {source}");
                sections.push(PrimerSection { source, title, body: err.to_string() });
                failed.push(err.to_string());
            }
        }
    }
    if !failed.is_empty() && failed.len() == sections.len() {
        return Err(KnowledgeError::Other(failed.join("; ")));
    }
    Ok(Primer { sections })
}

#[async_trait]
impl Knowledge for Sources {
    async fn sources(&self) -> Vec<SourceInfo> {
        let mut all = Vec::new();
        for part in &self.parts {
            all.extend(part.sources().await);
        }
        all
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut all = Vec::new();
        for part in &self.parts {
            // A set with every source off isn't even asked: that could start a server (D-147).
            if !self.any_enabled(part.as_ref()).await {
                continue;
            }
            all.extend(part.tools().await);
        }
        all.retain(|tool| self.is_enabled(&tool.source));
        all
    }

    async fn primer(&self, workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        let mut parts = Vec::new();
        for part in &self.parts {
            let sources = part.sources().await;
            let Some(first) = sources.iter().find(|info| self.is_enabled(&info.id)) else { continue };
            let sections = part.primer(workspace).await.map(|mut primer| {
                primer.sections.retain(|section| self.is_enabled(&section.source));
                primer.sections
            });
            parts.push((first.id.clone(), sections));
        }
        primed(parts)
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        self.refused(source)?;
        self.owner(source).await?.call(id, source, tool, args).await
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        self.refused(source)?;
        self.owner(source).await?.record(id, source, entry).await
    }

    async fn index(&self, source: &SourceId, workspace: &WorkspaceInfo) -> Result<String, KnowledgeError> {
        self.refused(source)?;
        self.owner(source).await?.index(source, workspace).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use breacher_contracts::conformance::knowledge::run;
    use serde_json::json;

    use super::*;
    use crate::{CodeGraph, fake::FakeKnowledge};

    fn both() -> Sources {
        let nowhere = std::env::temp_dir().join("breacher-sources-no-workspace");
        Sources::new(vec![Arc::new(FakeKnowledge), Arc::new(CodeGraph::discover(nowhere))])
    }

    fn workspace() -> WorkspaceInfo {
        WorkspaceInfo { name: "w".into(), root: PathBuf::from("/nowhere") }
    }

    #[tokio::test]
    async fn the_sets_conform_together() {
        run(&both()).await;
    }

    #[tokio::test]
    async fn every_set_is_listed_in_order() {
        let ids: Vec<String> = both().sources().await.iter().map(|source| source.id.to_string()).collect();
        assert_eq!(ids, ["notes", "vault", "codegraph"]);
    }

    #[tokio::test]
    async fn a_call_and_an_index_go_to_the_set_that_owns_the_source() {
        let sources = both();
        let seen = sources.call(ActionId::new("a1"), &SourceId::new("notes"), "search", json!({})).await.unwrap();
        assert_eq!(seen.action_id, ActionId::new("a1"));
        let notes = sources.index(&SourceId::new("notes"), &workspace()).await.unwrap_err();
        assert!(matches!(notes, KnowledgeError::Unsupported(_)), "the fake's answer: {notes:?}");
        let graph = sources.index(&SourceId::new("codegraph"), &workspace()).await.unwrap_err();
        assert!(
            matches!(&graph, KnowledgeError::Other(why) if why.contains("codegraph")),
            "CodeGraph's answer: {graph:?}"
        );
    }

    #[tokio::test]
    async fn a_disabled_source_is_listed_but_offers_and_takes_nothing() {
        let sources = both();
        sources.set_enabled(&SourceId::new("notes"), false);
        assert!(!sources.is_enabled(&SourceId::new("notes")));
        assert!(sources.is_enabled(&SourceId::new("vault")));
        // Still listed (so the panel can turn it back on), but off.
        assert!(sources.sources().await.iter().any(|known| known.id.as_str() == "notes"));
        assert!(sources.tools().await.iter().all(|tool| tool.source.as_str() != "notes"));
        assert!(sources.primer(&workspace()).await.unwrap().sections.iter().all(|s| s.source.as_str() != "notes"));
        let err = sources.call(ActionId::new("a1"), &SourceId::new("notes"), "search", json!({})).await.unwrap_err();
        assert_eq!(err, KnowledgeError::SourceUnavailable(SourceId::new("notes")));
        sources.set_enabled(&SourceId::new("notes"), true);
        assert!(sources.tools().await.iter().any(|tool| tool.source.as_str() == "notes"));
    }

    /// A set whose primer can't be read.
    struct Unprimed;

    #[async_trait]
    impl Knowledge for Unprimed {
        async fn sources(&self) -> Vec<SourceInfo> {
            let status = breacher_contracts::SourceStatus::Ready;
            vec![SourceInfo { id: SourceId::new("mem"), name: "Memory".into(), status }]
        }

        async fn tools(&self) -> Vec<ToolSpec> {
            Vec::new()
        }

        async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
            Err(KnowledgeError::Other("the worker is down".into()))
        }

        async fn call(
            &self,
            _id: ActionId,
            source: &SourceId,
            _tool: &str,
            _args: serde_json::Value,
        ) -> Result<Observation, KnowledgeError> {
            Err(KnowledgeError::SourceUnavailable(source.clone()))
        }

        async fn record(
            &self,
            _id: ActionId,
            source: &SourceId,
            _entry: KnowledgeEntry,
        ) -> Result<Observation, KnowledgeError> {
            Err(KnowledgeError::SourceUnavailable(source.clone()))
        }
    }

    #[tokio::test]
    async fn a_primer_that_fails_costs_only_its_own_sections() {
        let sources = Sources::new(vec![Arc::new(Unprimed), Arc::new(FakeKnowledge)]);
        let sections = sources.primer(&workspace()).await.unwrap().sections;
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "Not loaded: mem");
        assert!(sections[0].body.contains("the worker is down"));
        assert_eq!(sections[1].body, "canned primer body");

        sources.set_enabled(&SourceId::new("mem"), false);
        assert_eq!(sources.primer(&workspace()).await.unwrap().sections.len(), 1, "one that is off isn't asked");

        let nothing_else = Sources::new(vec![Arc::new(Unprimed)]).primer(&workspace()).await;
        assert_eq!(nothing_else.unwrap_err(), KnowledgeError::Other("the worker is down".into()));
    }

    #[tokio::test]
    async fn a_source_nobody_owns_is_unavailable() {
        let ghost = SourceId::new("ghost");
        let err = both().call(ActionId::new("a1"), &ghost, "x", json!({})).await.unwrap_err();
        assert_eq!(err, KnowledgeError::SourceUnavailable(ghost));
    }
}
