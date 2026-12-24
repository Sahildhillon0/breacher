//! Fakes for the db contract.

use std::sync::Mutex;

use async_trait::async_trait;

use breacher_contracts::{
    AccountUsage, Engagement, EngagementId, EvidenceId, EvidenceItem, Message, NewEngagement, NewEvidence, NewSession,
    SearchHit, SessionInfo, SessionRecord, Store, StoreError, Timestamp, UsageRecord,
};

/// An in-memory [`Store`] fake.
#[derive(Debug, Default)]
pub struct MemoryStore {
    sessions: Mutex<Vec<SessionRecord>>,
    usage: Mutex<Vec<(breacher_contracts::SessionId, UsageRecord)>>,
    engagements: Mutex<Vec<Engagement>>,
    evidence: Mutex<Vec<EvidenceItem>>,
}

/// A random 8-byte id as 16 hex characters, like the SQLite store's `randomblob(8)`: two Breacher
/// users' sessions must never share an id (OpenCode Go routes a conversation by it).
fn random_id() -> Result<String, StoreError> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).map_err(|err| StoreError::Backend(err.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[async_trait]
impl Store for MemoryStore {
    async fn create_session(&self, new: NewSession) -> Result<SessionInfo, StoreError> {
        if let Some(id) = &new.engagement {
            self.load_engagement(id).await?;
        }
        let mut all = self.sessions.lock().unwrap();
        let info = SessionInfo {
            id: breacher_contracts::SessionId::new(random_id()?),
            workspace: new.workspace,
            account: new.account,
            started_at: new.started_at,
            first_message: None,
            engagement: new.engagement,
        };
        all.push(SessionRecord { info: info.clone(), messages: vec![], actions: vec![] });
        Ok(info)
    }

    async fn load_session(&self, id: &breacher_contracts::SessionId) -> Result<SessionRecord, StoreError> {
        let all = self.sessions.lock().unwrap();
        all.iter().find(|s| &s.info.id == id).cloned().ok_or_else(|| StoreError::NotFound(id.clone()))
    }

    async fn append_message(&self, id: &breacher_contracts::SessionId, message: Message) -> Result<(), StoreError> {
        let mut all = self.sessions.lock().unwrap();
        let session = all.iter_mut().find(|s| &s.info.id == id).ok_or_else(|| StoreError::NotFound(id.clone()))?;
        if let (None, breacher_contracts::Role::User, breacher_contracts::Content::Text { text }) =
            (&session.info.first_message, message.role, &message.content)
        {
            session.info.first_message = Some(text.clone());
        }
        session.messages.push(message);
        Ok(())
    }

    async fn append_action(
        &self,
        id: &breacher_contracts::SessionId,
        record: breacher_contracts::ActionRecord,
    ) -> Result<(), StoreError> {
        let mut all = self.sessions.lock().unwrap();
        let session = all.iter_mut().find(|s| &s.info.id == id).ok_or_else(|| StoreError::NotFound(id.clone()))?;
        session.actions.push(record);
        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        let mut list: Vec<_> = self.sessions.lock().unwrap().iter().map(|s| s.info.clone()).collect();
        list.sort_by_key(|s| std::cmp::Reverse(s.started_at));
        Ok(list)
    }

    async fn search(&self, query: &str) -> Result<Vec<SearchHit>, StoreError> {
        let q = query.to_lowercase();
        let mut hits = vec![];
        for session in self.sessions.lock().unwrap().iter() {
            for message in &session.messages {
                if let breacher_contracts::Content::Text { text } = &message.content {
                    if text.to_lowercase().contains(&q) {
                        hits.push(SearchHit { session: session.info.id.clone(), snippet: text.clone() });
                    }
                }
            }
        }
        Ok(hits)
    }

    async fn record_usage(&self, id: &breacher_contracts::SessionId, record: UsageRecord) -> Result<(), StoreError> {
        if !self.sessions.lock().unwrap().iter().any(|s| &s.info.id == id) {
            return Err(StoreError::NotFound(id.clone()));
        }
        self.usage.lock().unwrap().push((id.clone(), record));
        Ok(())
    }

    async fn usage_by_account(&self) -> Result<Vec<AccountUsage>, StoreError> {
        let mut rows: Vec<AccountUsage> = Vec::new();
        for (_, record) in self.usage.lock().unwrap().iter() {
            let i = match rows.iter().position(|r| r.account == record.account) {
                Some(i) => i,
                None => {
                    rows.push(AccountUsage::new(record.account.clone()));
                    rows.len() - 1
                }
            };
            rows[i].add(record.usage.as_ref());
        }
        rows.sort_by_cached_key(|row| row.account.to_string());
        Ok(rows)
    }

    async fn usage_of_session(
        &self,
        id: &breacher_contracts::SessionId,
    ) -> Result<Vec<breacher_contracts::AccountUsage>, StoreError> {
        let usage = self.usage.lock().unwrap();
        Ok(breacher_contracts::AccountUsage::per_account(
            usage.iter().filter(|(session, _)| session == id).map(|(_, record)| record),
        ))
    }

    async fn create_engagement(&self, new: NewEngagement) -> Result<Engagement, StoreError> {
        let engagement = Engagement {
            id: EngagementId::new(random_id()?),
            kind: new.kind,
            title: new.title,
            workspace: new.workspace,
            targets: new.targets,
            scope: new.scope,
            toolkit: new.toolkit,
            flag_format: new.flag_format,
            created_at: new.created_at,
        };
        self.engagements.lock().unwrap().push(engagement.clone());
        Ok(engagement)
    }

    async fn load_engagement(&self, id: &EngagementId) -> Result<Engagement, StoreError> {
        self.engagements
            .lock()
            .unwrap()
            .iter()
            .find(|e| &e.id == id)
            .cloned()
            .ok_or_else(|| StoreError::EngagementNotFound(id.clone()))
    }

    async fn list_engagements(&self) -> Result<Vec<Engagement>, StoreError> {
        let mut list = self.engagements.lock().unwrap().clone();
        list.sort_by_key(|e| std::cmp::Reverse(e.created_at));
        Ok(list)
    }

    async fn update_engagement(&self, engagement: &Engagement) -> Result<(), StoreError> {
        let mut all = self.engagements.lock().unwrap();
        match all.iter_mut().find(|e| e.id == engagement.id) {
            Some(slot) => {
                *slot = engagement.clone();
                Ok(())
            }
            None => Err(StoreError::EngagementNotFound(engagement.id.clone())),
        }
    }

    async fn append_evidence(&self, new: NewEvidence) -> Result<EvidenceItem, StoreError> {
        self.load_engagement(&new.engagement).await?;
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let item = EvidenceItem {
            id: EvidenceId::new(random_id()?),
            engagement: new.engagement,
            kind: new.kind,
            at: Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
        };
        self.evidence.lock().unwrap().push(item.clone());
        Ok(item)
    }

    async fn load_evidence(&self, engagement: &EngagementId) -> Result<Vec<EvidenceItem>, StoreError> {
        Ok(self.evidence.lock().unwrap().iter().filter(|e| &e.engagement == engagement).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::conformance::store::run;
    use breacher_contracts::{NewSession, Store, Timestamp};

    use super::MemoryStore;

    #[tokio::test]
    async fn memory_store_conforms() {
        run(MemoryStore::default).await;
    }

    #[tokio::test]
    async fn evidence_appends_and_loads_oldest_first() {
        use breacher_contracts::{
            Category, EngagementId, EngagementKind, EvidenceKind, NewEngagement, NewEvidence, Scope, ToolkitProfile,
            WorkspaceInfo,
        };
        let store = MemoryStore::default();
        let engagement = store
            .create_engagement(NewEngagement {
                kind: EngagementKind::Ctf { category: Category::Web },
                title: "login".into(),
                workspace: WorkspaceInfo { name: "w".into(), root: std::path::PathBuf::from("/w") },
                targets: vec![],
                scope: Scope::empty(),
                toolkit: ToolkitProfile::default(),
                flag_format: None,
                created_at: Timestamp(0),
            })
            .await
            .unwrap()
            .id;
        assert!(store.load_evidence(&engagement).await.unwrap().is_empty(), "no evidence yet");
        let first = store
            .append_evidence(NewEvidence {
                engagement: engagement.clone(),
                kind: EvidenceKind::Flag { value: "flag{one}".into() },
            })
            .await
            .unwrap();
        let second = store
            .append_evidence(NewEvidence {
                engagement: engagement.clone(),
                kind: EvidenceKind::Note { text: "a note".into() },
            })
            .await
            .unwrap();
        let loaded = store.load_evidence(&engagement).await.unwrap();
        assert_eq!(loaded, vec![first, second], "evidence loads oldest first");
        assert!(store.load_evidence(&EngagementId::new("ghost")).await.unwrap().is_empty(), "unknown engagement");
    }

    /// The ids are random like the SQLite store's, not `s1`, `s2`…: they travel to providers as
    /// the session header, so two users must never share one.
    #[tokio::test]
    async fn session_ids_are_random_hex() {
        let store = MemoryStore::default();
        let new = || NewSession {
            workspace: breacher_contracts::WorkspaceInfo { name: "w".into(), root: std::path::PathBuf::from("/w") },
            account: breacher_contracts::AccountRef::new("local", "default"),
            started_at: Timestamp(0),
            engagement: None,
        };
        let first = store.create_session(new()).await.unwrap().id;
        let second = store.create_session(new()).await.unwrap().id;
        for id in [&first, &second] {
            assert_eq!(id.as_str().len(), 16, "{id}");
            assert!(id.as_str().chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        }
        assert_ne!(first, second);
    }
}
