//! Ports the harness implements for the controller.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{ActionRequest, ApprovedBy, Event, Plan, PlanVerdict, Verdict};

/// Whether the approval mode may answer for the human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asking {
    /// As the mode says: in Auto the action is approved without a prompt.
    ByMode,
    /// The human is asked even in Auto (reading a file that usually holds secrets).
    Always,
}

/// What an [`ApprovalPort`] answered, and who did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// The answer.
    pub verdict: Verdict,
    /// Who or what gave it, for the record of an allowed action. Only the port knows: the mode
    /// can change while a prompt is open. `None` when it doesn't say.
    pub by: Option<ApprovedBy>,
}

/// Asks the human about an action.
///
/// Contract: returns [`Verdict::Allow`] or [`Verdict::Deny`]. The controller treats any
/// [`Verdict::Ask`] as a denial. With [`Asking::Always`] a mode that approves by itself (Auto)
/// must still ask.
#[async_trait]
pub trait ApprovalPort: Send + Sync {
    /// Shows the request and the policy's reason, and waits for a decision.
    async fn ask(&self, request: &ActionRequest, reason: &str, asking: Asking) -> Verdict;

    /// [`ask`](Self::ask), and who answered: [`ApprovedBy::User`] for a prompt the human
    /// answered, [`ApprovedBy::Auto`] when Auto approved, a prompt already open included,
    /// [`ApprovedBy::Ci`] for a front-end without a human. The default asks and doesn't say.
    async fn decide(&self, request: &ActionRequest, reason: &str, asking: Asking) -> Decision {
        Decision { verdict: self.ask(request, reason, asking).await, by: None }
    }

    /// Shows a plan (plan mode, #2) and waits for the human's answer: approve it whole or with
    /// steps removed and commands edited, reject it, or send feedback. Never answered by Auto:
    /// a plan is always the human's to approve.
    async fn ask_plan(&self, plan: &Plan) -> PlanVerdict;
}

/// Receives events from the controller. Must not block; buffer or drop instead.
pub trait EventSink: Send + Sync {
    /// Delivers one event.
    fn emit(&self, event: Event);
}
