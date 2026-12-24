//! Local-model profiles (#13, D-110): how a model on the user's own server is run, and how much
//! context it really has (D-109).
//!
//! A profile is the user's, per local account: a cap on the context, the output limit, sampling,
//! the tool-call mode, reasoning effort, parallel calls, extra instructions and the timeout.
//! Presets fill one in for common models.
//!
//! The context is never assumed: before each step the server is asked what the model is loaded
//! with (LM Studio: `GET /api/v0/models/{id}`, `loaded_context_length`; Ollama: `GET /api/ps`,
//! `context_length`; llama.cpp: `GET /props`, `n_ctx`). A server sets it when it loads the model,
//! not per request (Ollama ignores `num_ctx` on `/v1`, checked 2026-12-03), so Breacher reads it and
//! trims to it; it never loads or reloads models itself (how a model sits in GPU memory is the
//! user's choice). A model not loaded yet is loaded by the request at the server's default, which
//! can't be read before: that step runs at the profile's context window when one is set, and is an
//! error that says so otherwise; the next step reads the real size.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How tools reach the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    /// The server's own tool calling (`tools`, `tool_calls`).
    #[default]
    Native,
    /// For models without tool calling: the tools are described in the system prompt and the
    /// model answers with a JSON block, which Breacher reads as the call (D-111).
    Prompted,
}

/// How a local model is run. `None` everywhere is the server's own default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// The most context to use, in tokens; the size the server loaded the model with wins when
    /// smaller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Output token cap per step (reasoning included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub tool_mode: ToolMode,
    /// `low`, `medium` or `high`, for models that reason (sent as `reasoning_effort`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Whether the model may call several tools in one step (`parallel_tool_calls`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Added to the system prompt, after Breacher's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_instructions: Option<String>,
    /// How long to wait for the server between bytes, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// A profile's numbers are never NaN (JSON has none, and `check` keeps each one in range), so
/// equality is total.
impl Eq for Profile {}

/// The longest extra instructions kept (a profile is stored next to its account).
pub const MAX_EXTRA_INSTRUCTIONS: usize = 400;

/// The reasoning efforts sent.
pub const EFFORTS: [&str; 3] = ["low", "medium", "high"];

impl Profile {
    /// Why the profile can't be used, if it can't: every number in range, a known effort.
    pub fn check(&self) -> Result<(), String> {
        if self.context_window.is_some_and(|n| !(1_024..=4_194_304).contains(&n)) {
            return Err("the context window must be between 1024 and 4194304 tokens".into());
        }
        if self.max_output_tokens.is_some_and(|n| !(16..=1_048_576).contains(&n)) {
            return Err("the output limit must be between 16 and 1048576 tokens".into());
        }
        if self.temperature.is_some_and(|t| !(0.0..=2.0).contains(&t)) {
            return Err("the temperature must be between 0 and 2".into());
        }
        if self.top_p.is_some_and(|p| !(0.0..=1.0).contains(&p) || p == 0.0) {
            return Err("top-p must be above 0 and at most 1".into());
        }
        if self.reasoning_effort.as_deref().is_some_and(|e| !EFFORTS.contains(&e)) {
            return Err(format!("the reasoning effort must be one of {}", EFFORTS.join(", ")));
        }
        if self.extra_instructions.as_ref().is_some_and(|t| t.chars().count() > MAX_EXTRA_INSTRUCTIONS) {
            return Err(format!("the extra instructions are longer than {MAX_EXTRA_INSTRUCTIONS} characters"));
        }
        if self.timeout_secs.is_some_and(|s| !(10..=3_600).contains(&s)) {
            return Err("the timeout must be between 10 and 3600 seconds".into());
        }
        Ok(())
    }
}

/// A preset's name and settings for a model, by its id. Sampling is left to the model's own
/// defaults, which LM Studio and Ollama ship with each model (Ollama's `qwen3.8` carries
/// temperature 1, top-p 0.95, top-k 20); a preset only makes room for reasoning in the output and,
/// for gpt-oss, asks for medium effort (LM Studio offers low, medium and high, low by default).
pub fn preset(model: &str) -> Option<(&'static str, Profile)> {
    let id = model.to_lowercase();
    let output = |max_output_tokens| Profile { max_output_tokens: Some(max_output_tokens), ..Profile::default() };
    if id.contains("gpt-oss") {
        Some(("gpt-oss", Profile { reasoning_effort: Some("medium".into()), ..output(8_192) }))
    } else if id.contains("qwen") {
        Some(("Qwen", output(8_192)))
    } else if id.contains("llama") {
        Some(("Llama", output(4_096)))
    } else {
        None
    }
}

/// What the server says about the model's context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerContext {
    /// Loaded, with this many tokens of context.
    Loaded(u64),
    /// Not loaded: the next request loads it at the server's default. `max` is the most the
    /// model takes, when the server says.
    NotLoaded { max: Option<u64> },
    /// The server doesn't say (not LM Studio, Ollama or llama.cpp).
    Unknown,
}

impl ServerContext {
    /// The context window to trim to: the loaded size, capped by the profile; for a model not
    /// loaded, the profile's (the user said what their server loads it at; the next step reads the
    /// real size); when the server doesn't say, the profile's or `fallback`. `None`: not loaded and
    /// no profile value, so the size isn't known and isn't guessed (D-109).
    pub fn window(self, profile: Option<u64>, fallback: u64) -> Option<u64> {
        match self {
            Self::Loaded(n) => Some(profile.map_or(n, |cap| cap.min(n))),
            Self::NotLoaded { .. } => profile,
            Self::Unknown => Some(profile.unwrap_or(fallback)),
        }
    }
}

/// LM Studio's answer for one model (`/api/v0/models/{id}`).
pub(crate) fn from_lm_studio(value: &Value) -> Option<ServerContext> {
    if value["object"] != "model" {
        return None;
    }
    if let Some(n) = value["loaded_context_length"].as_u64().filter(|n| *n > 0) {
        return Some(ServerContext::Loaded(n));
    }
    Some(ServerContext::NotLoaded { max: value["max_context_length"].as_u64() })
}

/// Ollama's running models (`/api/ps`), for `model`.
pub(crate) fn from_ollama(value: &Value, model: &str) -> Option<ServerContext> {
    let models = value["models"].as_array()?;
    let same = |name: &str| name == model || name.strip_suffix(":latest") == Some(model);
    let loaded = models.iter().find(|m| m["name"].as_str().is_some_and(same) || m["model"].as_str().is_some_and(same));
    Some(match loaded.and_then(|m| m["context_length"].as_u64()) {
        Some(n) => ServerContext::Loaded(n),
        None => ServerContext::NotLoaded { max: None },
    })
}

/// llama.cpp's server properties (`/props`).
pub(crate) fn from_llama_cpp(value: &Value) -> Option<ServerContext> {
    value["default_generation_settings"]["n_ctx"].as_u64().filter(|n| *n > 0).map(ServerContext::Loaded)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_window_is_the_loaded_size_capped_by_the_profile() {
        assert_eq!(ServerContext::Loaded(8_192).window(None, 32_768), Some(8_192));
        assert_eq!(ServerContext::Loaded(131_072).window(Some(16_384), 32_768), Some(16_384));
        assert_eq!(ServerContext::Loaded(8_192).window(Some(16_384), 32_768), Some(8_192), "never more than loaded");
        let idle = ServerContext::NotLoaded { max: Some(131_072) };
        assert_eq!(idle.window(Some(32_768), 32_768), Some(32_768), "not loaded: what the user said it loads at");
        assert_eq!(idle.window(None, 32_768), None, "not loaded, nothing said: not guessed");
        assert_eq!(ServerContext::Unknown.window(None, 32_768), Some(32_768));
        assert_eq!(ServerContext::Unknown.window(Some(65_536), 32_768), Some(65_536));
    }

    #[test]
    fn each_server_says_it_its_own_way() {
        // As LM Studio answered on 2026-12-03, loaded at 8192 and not loaded.
        let loaded = json!({ "id": "openai/gpt-oss-20b", "object": "model", "state": "loaded",
            "max_context_length": 131_072, "loaded_context_length": 8_192 });
        assert_eq!(from_lm_studio(&loaded), Some(ServerContext::Loaded(8_192)));
        let idle = json!({ "id": "openai/gpt-oss-20b", "object": "model", "state": "not-loaded", "max_context_length": 131_072 });
        assert_eq!(from_lm_studio(&idle), Some(ServerContext::NotLoaded { max: Some(131_072) }));
        assert_eq!(from_lm_studio(&json!({ "error": "nope" })), None);
        // As Ollama 0.40 answered.
        let ps = json!({ "models": [{ "name": "qwen3.8:27b-q4_K_M", "model": "qwen3.8:27b-q4_K_M", "context_length": 4_096 }] });
        assert_eq!(from_ollama(&ps, "qwen3.8:27b-q4_K_M"), Some(ServerContext::Loaded(4_096)));
        assert_eq!(from_ollama(&ps, "llama3"), Some(ServerContext::NotLoaded { max: None }));
        let latest = json!({ "models": [{ "name": "llama3:latest", "context_length": 8_192 }] });
        assert_eq!(from_ollama(&latest, "llama3"), Some(ServerContext::Loaded(8_192)));
        assert_eq!(from_ollama(&json!({ "data": [] }), "x"), None);
        assert_eq!(
            from_llama_cpp(&json!({ "default_generation_settings": { "n_ctx": 16_384 } })),
            Some(ServerContext::Loaded(16_384))
        );
    }

    #[test]
    fn presets_follow_the_model_and_profiles_are_checked() {
        let (name, gpt) = preset("openai/gpt-oss-20b").unwrap();
        assert_eq!((name, gpt.temperature, gpt.reasoning_effort.as_deref()), ("gpt-oss", None, Some("medium")));
        assert_eq!(preset("qwen3.8:27b-q4_K_M").unwrap().1.max_output_tokens, Some(8_192));
        assert_eq!(preset("Meta-Llama-3.1-8B").unwrap().0, "Llama");
        assert_eq!(preset("mistral-small"), None);
        for (name, profile) in [preset("gpt-oss").unwrap(), preset("qwen").unwrap(), preset("llama").unwrap()] {
            assert_eq!(profile.check(), Ok(()), "{name}");
        }
        let bad = |profile: Profile| profile.check().unwrap_err();
        assert!(bad(Profile { temperature: Some(3.0), ..Profile::default() }).contains("temperature"));
        assert!(bad(Profile { top_p: Some(0.0), ..Profile::default() }).contains("top-p"));
        assert!(
            bad(Profile { reasoning_effort: Some("max".into()), ..Profile::default() }).contains("low, medium, high")
        );
        assert!(bad(Profile { context_window: Some(100), ..Profile::default() }).contains("context window"));
        let long = Profile { extra_instructions: Some("x".repeat(401)), ..Profile::default() };
        assert!(bad(long).contains("400"));
        let json = serde_json::to_string(&Profile { tool_mode: ToolMode::Prompted, ..Profile::default() }).unwrap();
        assert_eq!(json, r#"{"tool_mode":"prompted"}"#, "small enough to keep beside its account");
    }
}
