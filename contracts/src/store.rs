//! The [`Store`] contract: Breacher's own sessions.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    AccountRef, ActionRequest, CheckpointId, Engagement, EngagementId, EngagementKind, FlagFormat, Message,
    Observation, Scope, SessionId, StoreError, Target, Timestamp, ToolkitProfile, Usage, Verdict, WorkspaceInfo,
};

/// Input for [`Store::create_session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSession {
    /// The workspace.
    pub workspace: WorkspaceInfo,
    /// The account the session starts with.
    pub account: AccountRef,
    /// Start time.
    pub started_at: Timestamp,
    /// The engagement the session works on (Stage 18, #19); `None` for an ordinary session. It
    /// must be one the store has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engagement: Option<EngagementId>,
}

/// Summary of a stored session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Assigned by the store.
    pub id: SessionId,
    /// The workspace.
    pub workspace: WorkspaceInfo,
    /// The account the session started with.
    pub account: AccountRef,
    /// Start time.
    pub started_at: Timestamp,
    /// The text of the session's first [`Role::User`](crate::Role::User) text message, for
    /// session lists. `None` until one is appended; later messages never change it.
    pub first_message: Option<String>,
    /// The engagement the session was created with, for its whole life; `None` for an ordinary
    /// session and for every one stored before Stage 18.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engagement: Option<EngagementId>,
}

/// Input for [`Store::create_engagement`] (Stage 18, #19). Everything an [`Engagement`] holds
/// except the id, which the store assigns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewEngagement {
    /// CTF or bounty, with the kind-specific framing.
    pub kind: EngagementKind,
    /// A short human title.
    pub title: String,
    /// Where the engagement's files live.
    pub workspace: WorkspaceInfo,
    /// What the agent works against.
    pub targets: Vec<Target>,
    /// In/out-of-scope rules and rules of engagement.
    pub scope: Scope,
    /// Which tools to provision (#20).
    pub toolkit: ToolkitProfile,
    /// How a flag looks, for the verifier; `None` for a bounty engagement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag_format: Option<FlagFormat>,
    /// Creation time.
    pub created_at: Timestamp,
}

/// Who or what let an allowed action run (Stage 14): the audit says who approved each action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", content = "detail", rename_all = "snake_case")]
pub enum ApprovedBy {
    /// The user answered an approval prompt.
    User,
    /// Auto mode approved it without asking (D-052).
    Auto,
    /// A step of a plan the user approved as a whole (D-084).
    Plan,
    /// A policy rule allowed it without asking (what the rule is, in words).
    Policy(String),
    /// A non-interactive front-end (CI mode) approved it, as its
    /// [`ApprovalPort`](crate::ApprovalPort) says.
    Ci,
}

/// One action as it went through the loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRecord {
    /// What was proposed.
    pub request: ActionRequest,
    /// What the policy gate (or the human) decided.
    pub verdict: Verdict,
    /// Who or what approved it, for an action that was allowed (Stage 14). `None` for a
    /// refusal, and in records written before Stage 14.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<ApprovedBy>,
    /// The result, if it ran.
    pub observation: Option<Observation>,
    /// The checkpoint taken just before it ran, for an action that can change files: undoing
    /// it restores this one. Absent in records written before Stage 7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointId>,
    /// When the record was written.
    pub at: Timestamp,
}

/// A full stored session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// Summary.
    pub info: SessionInfo,
    /// Messages in append order.
    pub messages: Vec<Message>,
    /// Actions in append order.
    pub actions: Vec<ActionRecord>,
}

/// One think step's usage, as the store keeps it: which account paid, for which model (D-103).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// The account the step ran on.
    pub account: AccountRef,
    /// The model it asked.
    pub model: String,
    /// What the provider said the step used. `None`: the step's stream was cut (interrupted,
    /// or broken) before the provider said, so it may have been billed by an unknown amount.
    pub usage: Option<Usage>,
    /// When the step ended.
    pub at: Timestamp,
}

/// What one account has used, over every session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUsage {
    /// The account.
    pub account: AccountRef,
    /// Steps whose usage the provider reported.
    pub steps: u64,
    /// Their input tokens.
    pub input_tokens: u64,
    /// Their output tokens.
    pub output_tokens: u64,
    /// The cost of the priced ones, in millionths of a US dollar.
    pub cost_micro_usd: u64,
    /// Reported steps with no price: their tokens are counted, their cost isn't known.
    pub unpriced_steps: u64,
    /// Steps cut before the provider reported anything: neither tokens nor cost are known.
    pub unknown_steps: u64,
}

/// A search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// The session containing the match.
    pub session: SessionId,
    /// A short excerpt around the match.
    pub snippet: String,
}

/// Persists Breacher's own sessions.
///
/// Contract:
/// * appends are returned by [`Store::load_session`] in append order, exactly as given (every
///   [`Content`](crate::Content) variant round-trips, so a `Summary` stays a `Summary`);
/// * operations on an unknown session return [`StoreError::NotFound`];
/// * [`Store::list_sessions`] is newest first (by `started_at`);
/// * [`Store::search`] matches the text of [`Content::Text`](crate::Content::Text) messages
///   case-insensitively; snippets are short and drawn from the match;
/// * [`Store::usage_by_account`] adds up every [`Store::record_usage`] across sessions, one row
///   per account in `provider:account` order; an unknown cost is never counted as zero: it is counted in
///   `unpriced_steps`, or `unknown_steps` when the step's usage itself is unknown;
/// * [`Store::usage_of_account`] is that account's row, or one with nothing used.
#[async_trait]
pub trait Store: Send + Sync {
    /// Creates a session and assigns its id. One for an engagement the store doesn't have is
    /// refused with [`StoreError::EngagementNotFound`], and nothing is stored.
    async fn create_session(&self, new: NewSession) -> Result<SessionInfo, StoreError>;

    /// Loads a full session.
    async fn load_session(&self, id: &SessionId) -> Result<SessionRecord, StoreError>;

    /// Appends a message.
    async fn append_message(&self, id: &SessionId, message: Message) -> Result<(), StoreError>;

    /// Appends an action record.
    async fn append_action(&self, id: &SessionId, record: ActionRecord) -> Result<(), StoreError>;

    /// Lists sessions, newest first.
    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError>;

    /// Full-text search over message text.
    async fn search(&self, query: &str) -> Result<Vec<SearchHit>, StoreError>;

    /// Records one think step's usage in a session.
    async fn record_usage(&self, id: &SessionId, record: UsageRecord) -> Result<(), StoreError>;

    /// What each account has used, over every session.
    async fn usage_by_account(&self) -> Result<Vec<AccountUsage>, StoreError>;

    /// What one account has used, over every session. Asked before every step when the account
    /// has a budget, so a store that keeps many records should answer without reading them all,
    /// as the default does.
    async fn usage_of_account(&self, account: &AccountRef) -> Result<AccountUsage, StoreError> {
        let rows = self.usage_by_account().await?;
        Ok(rows.into_iter().find(|row| row.account == *account).unwrap_or_else(|| AccountUsage::new(account.clone())))
    }

    /// What each account used in one session (Stage 14: a resumed session's budgets count what
    /// it had already spent). An unknown session has used nothing.
    async fn usage_of_session(&self, id: &SessionId) -> Result<Vec<AccountUsage>, StoreError>;

    // --- Engagements (Stage 18, #19) ---
    //
    // The default implementations let a store that keeps no engagements (test fakes) compile
    // unchanged; the production stores override all four. `list_engagements` is newest first.

    /// Creates an engagement and assigns its id.
    async fn create_engagement(&self, new: NewEngagement) -> Result<Engagement, StoreError> {
        let _ = new;
        Err(StoreError::Backend("this store does not keep engagements".into()))
    }

    /// Loads an engagement, or [`StoreError::EngagementNotFound`].
    async fn load_engagement(&self, id: &EngagementId) -> Result<Engagement, StoreError> {
        Err(StoreError::EngagementNotFound(id.clone()))
    }

    /// Lists engagements, newest first.
    async fn list_engagements(&self) -> Result<Vec<Engagement>, StoreError> {
        Ok(Vec::new())
    }

    /// Replaces a stored engagement (its targets, scope or toolkit may have grown). The id must
    /// already exist, else [`StoreError::EngagementNotFound`].
    async fn update_engagement(&self, engagement: &Engagement) -> Result<(), StoreError> {
        Err(StoreError::EngagementNotFound(engagement.id.clone()))
    }

    // --- Evidence (Stage 21, #24/#25) ---
    //
    // The default implementations let a store that keeps no evidence (test fakes) compile unchanged;
    // the production stores override both.

    /// Appends an item to an engagement's evidence set and assigns its id.
    async fn append_evidence(&self, new: crate::NewEvidence) -> Result<crate::EvidenceItem, StoreError> {
        let _ = new;
        Err(StoreError::Backend("this store does not keep evidence".into()))
    }

    /// An engagement's evidence set, oldest first.
    async fn load_evidence(&self, engagement: &EngagementId) -> Result<Vec<crate::EvidenceItem>, StoreError> {
        let _ = engagement;
        Ok(Vec::new())
    }
}

impl AccountUsage {
    /// `records` added up per account, sorted by account.
    pub fn per_account<'a>(records: impl IntoIterator<Item = &'a UsageRecord>) -> Vec<Self> {
        let mut rows: Vec<Self> = Vec::new();
        for record in records {
            let i = match rows.iter().position(|r| r.account == record.account) {
                Some(i) => i,
                None => {
                    rows.push(Self::new(record.account.clone()));
                    rows.len() - 1
                }
            };
            rows[i].add(record.usage.as_ref());
        }
        rows.sort_by_cached_key(|row| row.account.to_string());
        rows
    }

    /// Nothing used yet.
    pub fn new(account: AccountRef) -> Self {
        Self {
            account,
            steps: 0,
            input_tokens: 0,
            output_tokens: 0,
            cost_micro_usd: 0,
            unpriced_steps: 0,
            unknown_steps: 0,
        }
    }

    /// Adds one step's record (of this account) to the totals.
    pub fn add(&mut self, usage: Option<&Usage>) {
        match usage {
            None => self.unknown_steps += 1,
            Some(usage) => {
                self.steps += 1;
                self.input_tokens += usage.input_tokens;
                self.output_tokens += usage.output_tokens;
                match usage.cost_micro_usd {
                    Some(cost) => self.cost_micro_usd += cost,
                    None => self.unpriced_steps += 1,
                }
            }
        }
    }
}
