//! The [`Brain`] contract: context in, intents out. Never executes anything.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{ActionRequest, BoxStream, BrainError, Context, ProviderId};

/// What the brain wants to happen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "intent", rename_all = "snake_case")]
pub enum Intent {
    /// Say something to the user (the full text; deltas were streamed before).
    Say {
        /// The text.
        text: String,
    },
    /// Propose an action. It goes through the controller's policy gate.
    Act {
        /// The proposal.
        request: ActionRequest,
    },
    /// The task is finished.
    Done {
        /// Short summary of what was done.
        summary: String,
    },
    /// Propose a plan to be approved as a whole (plan mode, #2). Only when the context says
    /// the agent is [`planning`](crate::Context::planning).
    Plan {
        /// The plan.
        plan: crate::Plan,
    },
    /// The model tried to propose a plan, but its input couldn't be read (a step without its
    /// edits, a value of the wrong type). The controller tells the agent why, and it may try
    /// again; other malformed tool calls end the step as a [`BrainError`](crate::BrainError).
    InvalidPlan {
        /// What was wrong, for the agent.
        why: String,
    },
}

/// Token usage and cost of one think step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Input tokens the provider served from its own cache, when it says (0 when it doesn't).
    #[serde(default)]
    pub cached_tokens: u64,
    /// Cost in millionths of a US dollar, if known.
    pub cost_micro_usd: Option<u64>,
}

/// One item of a think stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BrainEvent {
    /// A piece of streamed text.
    TextDelta {
        /// The piece.
        text: String,
    },
    /// A complete intent. A stream may contain several (e.g. parallel tool calls).
    Intent {
        /// The intent.
        intent: Intent,
    },
    /// Provider-owned data to keep in the conversation, in stream order relative to the
    /// intents around it (e.g. a signed thinking block that precedes a tool call). The
    /// controller records it as [`Content::Reasoning`](crate::Content::Reasoning) without showing
    /// it, and the brain gets it back in later contexts.
    Reasoning {
        /// The provider that produced it.
        provider: ProviderId,
        /// The provider's own representation.
        data: serde_json::Value,
    },
    /// Reasoning text as it streams, for the thinking line. Providers send it when they have
    /// readable reasoning; the provider-owned form above is still what is replayed.
    ReasoningDelta {
        /// The piece.
        text: String,
    },
    /// Usage for this step, usually last.
    Usage {
        /// The usage.
        usage: Usage,
    },
}

/// Describes a brain implementation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrainInfo {
    /// The provider, e.g. `anthropic`.
    pub provider: ProviderId,
    /// The default model.
    pub model: String,
    /// The context window requests are sized against, when it is known before one is made:
    /// the left pane shows how much of it the latest step used.
    #[serde(default)]
    pub context_window: Option<u64>,
}

/// The stream returned by [`Brain::think`].
pub type BrainStream = BoxStream<'static, Result<BrainEvent, BrainError>>;

/// Turns a [`Context`] into a stream of [`BrainEvent`]s.
///
/// Contract:
/// * the stream terminates and yields at least one [`BrainEvent::Intent`];
/// * every [`Intent::Act`] carries a non-empty, per-stream-unique [`ActionId`](crate::ActionId);
/// * the brain never executes actions and never reads files or env vars itself;
/// * credentials come from [`Credentials`](crate::Credentials) for `context.account`.
#[async_trait]
pub trait Brain: Send + Sync {
    /// Static description.
    fn describe(&self) -> BrainInfo;

    /// Starts one think step.
    async fn think(&self, context: Context) -> Result<BrainStream, BrainError>;
}
