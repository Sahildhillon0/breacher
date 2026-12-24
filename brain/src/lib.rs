//! `breacher-brain` — turns context into intents (talk, act, done) via an LLM.
//!
//! Stage 3: [`AnthropicBrain`] talks to Claude over the Messages API, and [`OpenAiCompatBrain`]
//! to any OpenAI-compatible server (local models through LM Studio or Ollama), both with
//! streaming and tool use. More providers arrive in Stage 9.

pub mod fake;
mod providers;

pub use providers::anthropic::{
    AnthropicBrain, AnthropicConfig, AnthropicRoute, DEFAULT_BASE_URL, DEFAULT_MODEL, Effort,
};
#[cfg(feature = "replay")]
pub use providers::common::replay::Replay;
pub use providers::gemini::{GEMINI_URL, GeminiBrain, GeminiConfig, VertexRoute};
pub use providers::openai::{OPENAI_URL, OpenAiBrain, OpenAiConfig};
pub use providers::openai_compat::{
    EFFORTS, GROQ_URL, MAX_EXTRA_INSTRUCTIONS, MISTRAL_URL, ModelInfo, ModelLimits, OPENROUTER_URL, OpenAiCompatBrain,
    OpenAiCompatConfig, Prices, Profile, Quirks, ServerContext, ToolMode, preset,
};
