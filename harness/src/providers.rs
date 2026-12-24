//! The providers Breacher reaches with an API key (D-102): what each is called, where its key comes
//! from, and how its brain is made. Anthropic keeps its own setup (no model picker at sign-in; its
//! model is changed from the accounts screen); local servers and OpenRouter have theirs.

use std::sync::Arc;

use breacher_brain::{
    AnthropicBrain, AnthropicConfig, GeminiBrain, GeminiConfig, ModelInfo, ModelLimits, OpenAiBrain, OpenAiCompatBrain,
    OpenAiCompatConfig, OpenAiConfig,
};
use breacher_contracts::{AccountRef, Brain, BrainError, Credentials};

/// A provider reached with an API key and a model the user picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyProvider {
    /// The provider id its accounts are under.
    pub(crate) id: &'static str,
    /// Its name, for the screen.
    pub(crate) name: &'static str,
    /// Where the user gets a key.
    pub(crate) console: &'static str,
    /// The server's URL is the user's (an OpenAI-compatible server they name).
    pub(crate) custom_url: bool,
}

/// Gemini, through the native API (D-099).
pub(crate) const GEMINI: KeyProvider =
    KeyProvider { id: "gemini", name: "Google Gemini", console: "aistudio.google.com/apikey", custom_url: false };
/// OpenAI, through the Responses API (D-100).
pub(crate) const OPENAI: KeyProvider =
    KeyProvider { id: "openai", name: "OpenAI", console: "platform.openai.com/api-keys", custom_url: false };
/// Mistral (D-101).
pub(crate) const MISTRAL: KeyProvider =
    KeyProvider { id: "mistral", name: "Mistral", console: "console.mistral.ai/api-keys", custom_url: false };
/// Groq (D-101).
pub(crate) const GROQ: KeyProvider =
    KeyProvider { id: "groq", name: "Groq", console: "console.groq.com/keys", custom_url: false };
/// OpenCode Go, the subscription to OpenCode's models, with a Go key from its console.
pub(crate) const OPENCODE_GO: KeyProvider =
    KeyProvider { id: "opencode-go", name: "OpenCode Go", console: "opencode.ai/console/go", custom_url: false };
/// Any OpenAI-compatible server the user names, with a key (D-101).
pub(crate) const CUSTOM: KeyProvider = KeyProvider {
    id: "custom",
    name: "an OpenAI-compatible server",
    console: "the server's own settings",
    custom_url: true,
};

/// Every provider with a key and a model picker, in the order the setup screen lists them.
pub(crate) const KEY_PROVIDERS: [KeyProvider; 6] = [GEMINI, OPENAI, MISTRAL, GROQ, CUSTOM, OPENCODE_GO];

/// The provider with this id.
pub(crate) fn key_provider(id: &str) -> Option<KeyProvider> {
    KEY_PROVIDERS.into_iter().find(|p| p.id == id)
}

/// How to make a key provider's brain for a model (and, for a custom server, its URL).
pub(crate) fn hosting(provider: KeyProvider, model: &str, url: Option<&str>) -> Result<Hosting, String> {
    Ok(match provider.id {
        "gemini" => Hosting::Gemini(GeminiConfig::new(model)),
        "openai" => Hosting::OpenAi(OpenAiConfig::new(model)),
        "mistral" => Hosting::Compat(Box::new(OpenAiCompatConfig::mistral(model))),
        "groq" => Hosting::Compat(Box::new(OpenAiCompatConfig::groq(model))),
        "opencode-go" => Hosting::Compat(Box::new(OpenAiCompatConfig::opencode_go(model))),
        "custom" => {
            let url = url.ok_or("no URL is saved for this server")?;
            Hosting::Compat(Box::new(OpenAiCompatConfig::custom(url, model)))
        }
        other => return Err(format!("Breacher can't use {other} accounts yet")),
    })
}

/// What a hosted brain is made from.
#[derive(Debug, Clone)]
pub(crate) enum Hosting {
    /// Claude on a cloud (D-115); boxed, as it is far larger than the others.
    Anthropic(Box<AnthropicConfig>),
    Gemini(GeminiConfig),
    OpenAi(OpenAiConfig),
    /// Boxed: the profile makes it far larger than the others.
    Compat(Box<OpenAiCompatConfig>),
}

impl Hosting {
    /// The account's profile says how big its model's context really is: it wins over the
    /// provider's default. Nothing set: the default stays.
    pub(crate) fn with_context(self, window: Option<u64>) -> Self {
        let Some(window) = window else { return self };
        match self {
            Self::Anthropic(mut config) => {
                config.context_window = window;
                Self::Anthropic(config)
            }
            Self::Gemini(mut config) => {
                config.context_window = window;
                Self::Gemini(config)
            }
            Self::OpenAi(mut config) => {
                config.context_window = window;
                Self::OpenAi(config)
            }
            Self::Compat(mut config) => {
                config.context_window = window;
                Self::Compat(config)
            }
        }
    }
}

impl Hosting {
    /// Sized to what the server lists for its model; see [`sized`].
    pub(crate) fn with_limits(self, limits: ModelLimits) -> Self {
        match self {
            Self::Compat(config) => Self::Compat(Box::new(sized(*config, limits))),
            other => other,
        }
    }
}

/// Sizes `config` to what the server lists for its model: its window, and an answer no longer than
/// the model gives. What it didn't say stays the provider's default.
pub(crate) fn sized(mut config: OpenAiCompatConfig, limits: ModelLimits) -> OpenAiCompatConfig {
    config.context_window = limits.context_window.unwrap_or(config.context_window);
    config.max_output_tokens = limits.max_output_tokens.unwrap_or(u32::MAX).min(config.max_output_tokens);
    config
}

/// A brain for a key provider, with what setup needs from it besides thinking.
pub(crate) enum Hosted {
    Anthropic(Box<AnthropicBrain>),
    Gemini(GeminiBrain),
    OpenAi(OpenAiBrain),
    Compat(Box<OpenAiCompatBrain>),
}

impl Hosted {
    /// The network in production.
    pub(crate) fn real(credentials: Arc<dyn Credentials>, hosting: Hosting) -> Result<Self, BrainError> {
        Ok(match hosting {
            Hosting::Anthropic(config) => Self::Anthropic(Box::new(AnthropicBrain::new(credentials, *config)?)),
            Hosting::Gemini(config) => Self::Gemini(GeminiBrain::new(credentials, config)?),
            Hosting::OpenAi(config) => Self::OpenAi(OpenAiBrain::new(credentials, config)?),
            Hosting::Compat(config) => Self::Compat(Box::new(OpenAiCompatBrain::new(credentials, *config)?)),
        })
    }

    pub(crate) fn brain(self) -> Arc<dyn Brain> {
        match self {
            Self::Anthropic(brain) => Arc::new(*brain),
            Self::Gemini(brain) => Arc::new(brain),
            Self::OpenAi(brain) => Arc::new(brain),
            Self::Compat(brain) => Arc::new(*brain),
        }
    }

    pub(crate) async fn list_models(&self, account: &AccountRef) -> Result<Vec<ModelInfo>, BrainError> {
        match self {
            Self::Anthropic(_) => {
                Err(BrainError::Provider("a cloud's Claude models aren't listed: type the model's id".into()))
            }
            Self::Gemini(brain) => brain.list_models(account).await,
            Self::OpenAi(brain) => brain.list_models(account).await,
            Self::Compat(brain) => brain.list_models(account).await,
        }
    }

    /// What the provider's list says about `model`'s size; the ones with an API of their own don't.
    pub(crate) async fn model_limits(&self, account: &AccountRef, model: &str) -> Result<ModelLimits, BrainError> {
        match self {
            Self::Compat(brain) => brain.model_limits(account, model).await,
            Self::Anthropic(_) | Self::Gemini(_) | Self::OpenAi(_) => Ok(ModelLimits::default()),
        }
    }

    pub(crate) async fn verify(&self, account: &AccountRef) -> Result<(), BrainError> {
        match self {
            Self::Anthropic(brain) => brain.verify(account).await,
            Self::Gemini(brain) => brain.verify(account).await,
            Self::OpenAi(brain) => brain.verify(account).await,
            Self::Compat(brain) => brain.verify(account).await,
        }
    }
}

/// Makes a hosted brain (the network in production, recorded responses in tests).
pub(crate) type HostedFactory = dyn Fn(Arc<dyn Credentials>, Hosting) -> Result<Hosted, BrainError> + Send + Sync;

#[cfg(test)]
pub(crate) fn replaying(replay: &breacher_brain::Replay) -> Arc<HostedFactory> {
    let replay = replay.clone();
    Arc::new(move |credentials, hosting| {
        Ok(match hosting {
            Hosting::Anthropic(config) => {
                Hosted::Anthropic(Box::new(AnthropicBrain::replaying(credentials, *config, &replay)))
            }
            Hosting::Gemini(config) => Hosted::Gemini(GeminiBrain::replaying(credentials, config, &replay)),
            Hosting::OpenAi(config) => Hosted::OpenAi(OpenAiBrain::replaying(credentials, config, &replay)),
            Hosting::Compat(config) => {
                Hosted::Compat(Box::new(OpenAiCompatBrain::replaying(credentials, *config, &replay)))
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_is_asked_for_no_longer_an_answer_than_it_gives() {
        let groq = || OpenAiCompatConfig::groq("m");
        let of = |limits| {
            let config = sized(groq(), limits);
            (config.context_window, config.max_output_tokens)
        };
        assert_eq!(of(ModelLimits { context_window: Some(8_192), max_output_tokens: Some(4_096) }), (8_192, 4_096));
        // A model that could answer longer still gets the provider's default.
        assert_eq!(of(ModelLimits { context_window: None, max_output_tokens: Some(65_536) }), (128_000, 16_384));
        assert_eq!(of(ModelLimits::default()), (128_000, 16_384));
    }
}
