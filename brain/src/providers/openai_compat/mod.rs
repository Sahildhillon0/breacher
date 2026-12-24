//! [`OpenAiCompatBrain`]: any server that speaks the OpenAI Chat Completions API, with streaming
//! and tool calls. Stage 3 uses it for local models (LM Studio, Ollama); later stages for hosted
//! OpenAI-compatible providers.
//!
//! References: the OpenAI API spec (`CreateChatCompletionStreamResponse`,
//! `ChatCompletionMessageToolCallChunk`, `ChatCompletionRequestToolMessage`), LM Studio's
//! OpenAI-compatible endpoints (`http://localhost:1234/v1`) and Ollama's OpenAI compatibility
//! (`http://localhost:11434/v1`: streaming, tools and `stream_options.include_usage`).

pub(crate) mod errors;
mod profile;
mod prompted;
mod quirks;
mod request;
mod stream;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use breacher_contracts::{
    AccountRef, Brain, BrainError, BrainEvent, BrainInfo, BrainStream, Context, Credential, Credentials,
    CredentialsError, ProviderId, Role,
};

use self::stream::Decoder;
use crate::providers::common::sse::SseParser;
use crate::providers::common::transport::{self, Http, Method, Request, Response, Transport, header, is_loopback};
use crate::providers::common::{history, percent_encode, scrub, tools, trim};

/// Local models can take minutes to read a long prompt before the first token on a CPU.
const SLOW_READ_TIMEOUT: Duration = Duration::from_secs(900);
/// How long a model list or a key check may take in all.
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// The waits before retrying a rate-limited request (HTTP 429), when the server doesn't say how
/// long: three more tries, about 14 seconds in all.
const RATE_WAITS: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(8)];
/// The longest wait for a rate limit within a step, all tries together (a server that keeps
/// asking for 30 s mustn't keep the step silent for a minute and a half); past it the step fails.
const MAX_RATE_WAIT: Duration = Duration::from_secs(30);
/// The most of an error response body that is read.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Settings for [`OpenAiCompatBrain`]. The harness fills them from its config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatConfig {
    /// The provider whose accounts this brain serves, e.g. `local`.
    pub provider: ProviderId,
    /// The model id as the server names it; a context's `model` overrides it.
    pub model: String,
    /// Base URL (ending in `/v1`) for accounts whose credential doesn't carry one (API keys). A
    /// [`Credential::Local`] account's own base URL always wins.
    pub base_url: Option<String>,
    /// Output token cap per step, unless the context sets one; at most half the context window.
    pub max_output_tokens: u32,
    /// The model's context window in tokens; trimming keeps requests well inside it. The hosted
    /// defaults are guesses: [`OpenAiCompatBrain::model_limits`] asks the provider.
    pub context_window: u64,
    /// The longest silence while an answer is read, unless the profile sets one.
    pub read_timeout: Duration,
    /// Extra headers on every request (e.g. OpenRouter's app attribution). Never secrets.
    pub headers: Vec<(String, String)>,
    /// The server reports each step's cost as `usage.cost` in US dollars (OpenRouter does).
    /// Otherwise cost is `None` for hosted servers: never estimated.
    pub reports_cost: bool,
    /// A path that answers 200 only for a valid key (OpenRouter: `key`); `verify` checks it.
    pub key_check: Option<String>,
    /// How this provider differs from plain Chat Completions (D-101).
    pub quirks: Quirks,
    /// How the model is run (local servers, #13, D-110); the default changes nothing.
    pub profile: Profile,
    /// Ask the server, before each step, what context the model is loaded with, and trim to it
    /// (local servers, D-109).
    pub read_context: bool,
    /// A header that carries the session id on every chat request, so the provider can route a
    /// conversation to the same place and cache its prompt (OpenCode Go: `x-opencode-session`,
    /// required). The id is Breacher's own, never a secret.
    pub session_header: Option<&'static str>,
}

pub use self::profile::{EFFORTS, MAX_EXTRA_INSTRUCTIONS, Profile, ServerContext, ToolMode, preset};
pub use self::quirks::{Prices, Quirks};

/// Mistral's API.
pub const MISTRAL_URL: &str = "https://api.mistral.ai/v1";
/// Groq's OpenAI-compatible API.
pub const GROQ_URL: &str = "https://api.groq.com/openai/v1";

/// OpenCode Go's Chat Completions API (<https://opencode.ai/docs/go>): the Go plan's base URL
/// plus `/openai/v1`; every text model is served there, Console translating for the others.
pub const OPENCODE_GO_URL: &str = "https://opencode.ai/inference/go/openai/v1";

/// OpenRouter's API.
pub const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
/// The app URL sent to OpenRouter (its `HTTP-Referer` attribution header).
const BREACHER_URL: &str = "https://github.com/Sahildhillon0/breacher-harness";

impl OpenAiCompatConfig {
    /// Defaults sized for local models: a 32k window and 4k output.
    pub fn new(provider: impl Into<ProviderId>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            base_url: None,
            max_output_tokens: 4_096,
            context_window: 32_768,
            read_timeout: SLOW_READ_TIMEOUT,
            headers: Vec::new(),
            reports_cost: false,
            key_check: None,
            quirks: Quirks::default(),
            profile: Profile::default(),
            read_context: false,
            session_header: None,
        }
    }

    /// A model on the user's own server (LM Studio, Ollama, llama.cpp…), run as `profile` says,
    /// trimmed to the context the server has it loaded with (D-109, D-110).
    pub fn local(model: impl Into<String>, profile: Profile) -> Self {
        let defaults = Self::new("local", model);
        Self {
            max_output_tokens: profile.max_output_tokens.unwrap_or(defaults.max_output_tokens),
            profile,
            read_context: true,
            ..defaults
        }
    }

    /// Mistral (<https://docs.mistral.ai>): 9-character tool-call ids, an assistant turn between a
    /// tool result and the user, no `stream_options`, cost from Mistral's table.
    pub fn mistral(model: impl Into<String>) -> Self {
        Self {
            base_url: Some(MISTRAL_URL.into()),
            max_output_tokens: 16_384,
            context_window: 128_000,
            read_timeout: transport::READ_TIMEOUT,
            quirks: Quirks {
                nine_char_ids: true,
                no_user_after_tool: true,
                no_stream_options: true,
                prices: Prices::Mistral,
            },
            ..Self::new("mistral", model)
        }
    }

    /// Groq (<https://console.groq.com/docs>): plain Chat Completions, cost from Groq's table.
    pub fn groq(model: impl Into<String>) -> Self {
        Self {
            base_url: Some(GROQ_URL.into()),
            max_output_tokens: 16_384,
            context_window: 128_000,
            read_timeout: transport::READ_TIMEOUT,
            quirks: Quirks { prices: Prices::Groq, ..Quirks::default() },
            ..Self::new("groq", model)
        }
    }

    /// OpenCode Go (<https://opencode.ai/docs/go>), the subscription to OpenCode's curated
    /// models, with a Go key: plain Chat Completions at [`OPENCODE_GO_URL`]. Its usage counts
    /// against the plan's limits, so cost is never estimated. Go refuses a request without a stable
    /// session id per conversation in `x-opencode-session` (HTTP 400).
    pub fn opencode_go(model: impl Into<String>) -> Self {
        Self {
            base_url: Some(OPENCODE_GO_URL.into()),
            max_output_tokens: 16_384,
            context_window: 128_000,
            read_timeout: transport::READ_TIMEOUT,
            session_header: Some("x-opencode-session"),
            ..Self::new("opencode-go", model)
        }
    }

    /// A server the user names, with a key: plain Chat Completions at `base_url` (ending in `/v1`);
    /// cost unknown. Its accounts are under the provider `custom`. It may be the user's own slow
    /// machine, so it gets as long to answer as a local one.
    pub fn custom(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self { base_url: Some(base_url.into()), max_output_tokens: 8_192, ..Self::new("custom", model) }
    }

    /// OpenRouter (<https://openrouter.ai/docs>): the API at `https://openrouter.ai/api/v1`, the
    /// recommended `HTTP-Referer` and `X-OpenRouter-Title` headers, cost from `usage.cost`, and
    /// key checks at `GET /key`.
    pub fn openrouter(model: impl Into<String>) -> Self {
        Self {
            base_url: Some(OPENROUTER_URL.into()),
            max_output_tokens: 8_192,
            context_window: 128_000,
            read_timeout: transport::READ_TIMEOUT,
            headers: vec![
                ("http-referer".into(), BREACHER_URL.into()),
                ("x-openrouter-title".into(), "Breacher".into()),
            ],
            reports_cost: true,
            key_check: Some("key".into()),
            ..Self::new("openrouter", model)
        }
    }
}

/// A model a server offers. `None` means the server didn't say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// The id to request it by.
    pub id: String,
    /// Whether it can call tools.
    pub supports_tools: Option<bool>,
    /// Whether it costs nothing to use.
    pub free: Option<bool>,
}

/// The sizes a server's model list gives for a model. `None` means it didn't say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelLimits {
    /// The context window, in tokens.
    pub context_window: Option<u64>,
    /// The most output tokens in one answer.
    pub max_output_tokens: Option<u32>,
}

/// Where and how to reach the server for one request.
struct Endpoint {
    base_url: String,
    /// The bearer key, if the account has one.
    key: Option<String>,
    /// A local server: nothing is billed.
    local: bool,
}

/// Any OpenAI-compatible chat server. Fetches the account's credential on every request.
pub struct OpenAiCompatBrain {
    credentials: Arc<dyn Credentials>,
    config: OpenAiCompatConfig,
    transport: Arc<dyn Transport>,
    /// Which server's API last said the context (1 + its place in [`Server::ALL`]), asked first
    /// next time; 0 until one has.
    answered: AtomicUsize,
}

/// How long a question about the context may take: a server that hangs on a path it doesn't
/// know must not hold up the step for the profile's read timeout.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The servers whose own APIs say what context a model is loaded with.
#[derive(Clone, Copy)]
enum Server {
    LmStudio,
    Ollama,
    LlamaCpp,
}

impl Server {
    const ALL: [Self; 3] = [Self::LmStudio, Self::Ollama, Self::LlamaCpp];
}

impl fmt::Debug for OpenAiCompatBrain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatBrain").field("config", &self.config).finish_non_exhaustive()
    }
}

impl OpenAiCompatBrain {
    /// A brain that talks to the network.
    pub fn new(credentials: Arc<dyn Credentials>, config: OpenAiCompatConfig) -> Result<Self, BrainError> {
        let timeout = config.profile.timeout_secs.map_or(config.read_timeout, Duration::from_secs);
        let transport = Http::with_read_timeout(timeout).map_err(BrainError::Other)?;
        Ok(Self::with_transport(credentials, config, Arc::new(transport)))
    }

    fn with_transport(
        credentials: Arc<dyn Credentials>,
        config: OpenAiCompatConfig,
        transport: Arc<dyn Transport>,
    ) -> Self {
        Self { credentials, config, transport, answered: AtomicUsize::new(0) }
    }

    /// The models the account's server offers.
    pub async fn list_models(&self, account: &AccountRef) -> Result<Vec<ModelInfo>, BrainError> {
        Ok(parse_models(&self.model_list(account).await?))
    }

    /// The context window and output limit the account's server lists for `model`, for a hosted
    /// account's [`OpenAiCompatConfig`]: OpenRouter, Groq, Mistral and vLLM say, each in its own
    /// words. A local model's real size is [`Self::context_size`] instead.
    pub async fn model_limits(&self, account: &AccountRef, model: &str) -> Result<ModelLimits, BrainError> {
        let list = self.model_list(account).await?;
        let models = list["data"].as_array().into_iter().flatten();
        Ok(models.into_iter().find(|m| m["id"] == model).map(parse_limits).unwrap_or_default())
    }

    async fn model_list(&self, account: &AccountRef) -> Result<Value, BrainError> {
        let endpoint = self.endpoint(account).await?;
        let body = self.get(&endpoint, "models").await?;
        serde_json::from_slice(&body)
            .map_err(|_| BrainError::Provider("the server's model list is not valid JSON".into()))
    }

    /// The body `path` answers with, within [`LIST_TIMEOUT`]: someone is waiting at a screen.
    async fn get(&self, endpoint: &Endpoint, path: &str) -> Result<Vec<u8>, BrainError> {
        let answer = async {
            let response = self.send(endpoint, Method::Get, path, None, None).await?;
            if response.status != 200 {
                return Err(error_response(response, endpoint).await);
            }
            Ok(read_body(response.body).await)
        };
        tokio::time::timeout(LIST_TIMEOUT, answer).await.unwrap_or_else(|_| {
            Err(BrainError::Network(format!(
                "{} didn't answer within {} seconds",
                endpoint.base_url,
                LIST_TIMEOUT.as_secs()
            )))
        })
    }

    /// A free live check: the account's server answers, and offers the configured model.
    pub async fn verify(&self, account: &AccountRef) -> Result<(), BrainError> {
        if let Some(path) = &self.config.key_check {
            let endpoint = self.endpoint(account).await?;
            self.get(&endpoint, path).await?;
        }
        let models = self.list_models(account).await?;
        if models.iter().any(|m| m.id == self.config.model) {
            return Ok(());
        }
        let available: Vec<&str> = models.iter().map(|m| m.id.as_str()).take(10).collect();
        Err(BrainError::Provider(format!(
            "the server doesn't offer the model `{}`; it offers: {}",
            self.config.model,
            if available.is_empty() { "none".to_string() } else { available.join(", ") }
        )))
    }

    async fn endpoint(&self, account: &AccountRef) -> Result<Endpoint, BrainError> {
        if account.provider != self.config.provider {
            return Err(BrainError::Auth(format!("`{account}` is not a {} account", self.config.provider)));
        }
        let credential = match self.credentials.get(account).await {
            Ok(credential) => credential,
            Err(
                err @ (CredentialsError::NotFound(_) | CredentialsError::Expired(_) | CredentialsError::Invalid(_)),
            ) => {
                return Err(BrainError::Auth(err.to_string()));
            }
            Err(err) => return Err(BrainError::Other(err.to_string())),
        };
        let (base_url, key, local) = match credential {
            Credential::Local { base_url } => (base_url, None, true),
            Credential::ApiKey(key) | Credential::BearerToken { token: key, .. } => {
                let base_url = self.config.base_url.clone().ok_or_else(|| {
                    BrainError::Auth(format!("`{account}` has a key but no server URL is configured"))
                })?;
                (base_url, Some(key.expose().to_string()), false)
            }
            other => {
                return Err(BrainError::Auth(format!(
                    "`{account}` uses {:?} sign-in, which this brain doesn't support yet",
                    other.method()
                )));
            }
        };
        let base_url = base_url.trim_end_matches('/').to_string();
        if key.is_some() && base_url.starts_with("http://") && !is_loopback(&base_url) {
            return Err(BrainError::Auth(format!("refusing to send a key over plain http to {base_url}; use https")));
        }
        Ok(Endpoint { base_url, key, local })
    }

    async fn send(
        &self,
        endpoint: &Endpoint,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        session: Option<(&'static str, &str)>,
    ) -> Result<Response, BrainError> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.config.headers {
            let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) else {
                return Err(BrainError::Other(format!("the configured header `{name}` is invalid")));
            };
            headers.insert(name, value);
        }
        if let Some(key) = &endpoint.key {
            header(&mut headers, "authorization", &format!("Bearer {key}"), true).map_err(BrainError::Auth)?;
        }
        if let Some((name, id)) = session {
            header(&mut headers, name, id, false).map_err(BrainError::Other)?;
        }
        if body.is_some() {
            header(&mut headers, "content-type", "application/json", false).map_err(BrainError::Other)?;
        }
        let url = format!("{}/{path}", endpoint.base_url);
        self.transport.send(Request { method, url, headers, body }).await.map_err(|err| {
            let err = scrub(&err, endpoint.key.as_deref().unwrap_or_default());
            let hint = if endpoint.local { " Is the local server (LM Studio, Ollama…) running?" } else { "" };
            BrainError::Network(format!("couldn't reach {}: {err}.{hint}", endpoint.base_url))
        })
    }

    /// What context the account's server has `model` loaded with (LM Studio, Ollama or
    /// llama.cpp); [`ServerContext::Unknown`] when it doesn't say (D-109).
    pub async fn context_size(&self, account: &AccountRef, model: &str) -> Result<ServerContext, BrainError> {
        let endpoint = self.endpoint(account).await?;
        Ok(self.server_context(&endpoint, model).await)
    }

    async fn server_context(&self, endpoint: &Endpoint, model: &str) -> ServerContext {
        // The servers' own APIs sit beside `/v1`.
        let root = endpoint.base_url.strip_suffix("/v1").unwrap_or(&endpoint.base_url).to_string();
        let at = Endpoint { base_url: root, key: endpoint.key.clone(), local: endpoint.local };
        let ask = |path: String| {
            let at = &at;
            async move {
                let answer = async {
                    let response = self.send(at, Method::Get, &path, None, None).await.ok()?;
                    if response.status != 200 {
                        return None;
                    }
                    serde_json::from_slice::<Value>(&read_body(response.body).await).ok()
                };
                tokio::time::timeout(PROBE_TIMEOUT, answer).await.ok().flatten()
            }
        };
        let id = model.split('/').map(percent_encode).collect::<Vec<_>>().join("/");
        let last = self.answered.load(Ordering::Relaxed);
        let mut order: Vec<usize> = (0..Server::ALL.len()).collect();
        order.sort_by_key(|i| *i + 1 != last);
        for i in order {
            let found = match Server::ALL[i] {
                Server::LmStudio => ask(format!("api/v0/models/{id}")).await.as_ref().and_then(profile::from_lm_studio),
                Server::Ollama => ask("api/ps".into()).await.as_ref().and_then(|v| profile::from_ollama(v, model)),
                Server::LlamaCpp => ask("props".into()).await.as_ref().and_then(profile::from_llama_cpp),
            };
            if let Some(found) = found {
                self.answered.store(i + 1, Ordering::Relaxed);
                return found;
            }
        }
        ServerContext::Unknown
    }

    /// The request body for a context, trimmed to `window` tokens.
    fn body(&self, context: &Context, model: &str, window: u64) -> Result<(Value, tools::ToolMap), BrainError> {
        let (definitions, map) = tools::build(context);
        let profile = &self.config.profile;
        let prompted = profile.tool_mode == ToolMode::Prompted && !definitions.is_empty();
        let tools_value: Vec<Value> =
            if prompted { Vec::new() } else { definitions.iter().map(request::function_tool).collect() };
        let mut system = history::system(&context.instructions, &context.primer);
        if prompted {
            system.push_str("\n\n");
            system.push_str(&prompted::instructions(&definitions));
        }
        if let Some(extra) = profile.extra_instructions.as_deref().filter(|t| !t.trim().is_empty()) {
            system.push_str("\n\n## From the user's model profile\n\n");
            system.push_str(extra);
        }
        // An answer gets at most half the real context, so a preset's room for reasoning, or a
        // hosted default on a small model, never leaves none for the conversation (D-109).
        let max_tokens = context.limits.max_output_tokens.unwrap_or(self.config.max_output_tokens);
        let max_tokens = max_tokens.min(u32::try_from(window / 2).unwrap_or(u32::MAX));
        let fixed = trim::estimate(&json!(system)) + trim::estimate(&Value::Array(tools_value.clone()));
        let room = window.saturating_sub(u64::from(max_tokens)).saturating_sub(window / 10);
        if fixed >= room {
            let fix = if self.config.read_context {
                "load the model with a larger context (LM Studio: the model's context length; Ollama: \
                 OLLAMA_CONTEXT_LENGTH)"
            } else {
                "pick a model with a larger context (/model)"
            };
            return Err(BrainError::Provider(format!(
                "the model's context ({window} tokens) has no room for Breacher's instructions and tools (about {fixed} \
                 tokens) and a {max_tokens}-token answer; {fix}"
            )));
        }
        let fitted = trim::fit(&context.messages, None, room - fixed, window)?;
        let mut messages = request::messages(&system, &fitted.messages, fitted.trimmed);
        quirks::apply(&mut messages, self.config.quirks);
        if prompted {
            prompted::flatten(&mut messages);
        }
        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "max_tokens": max_tokens,
        });
        if !self.config.quirks.no_stream_options {
            body["stream_options"] = json!({ "include_usage": true });
        }
        if !tools_value.is_empty() {
            body["tools"] = Value::Array(tools_value);
            if let Some(parallel) = profile.parallel_tool_calls {
                body["parallel_tool_calls"] = json!(parallel);
            }
        }
        if let Some(temperature) = profile.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = profile.top_p {
            body["top_p"] = json!(top_p);
        }
        if let Some(effort) = &profile.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        Ok((body, map))
    }
}

#[async_trait]
impl Brain for OpenAiCompatBrain {
    fn describe(&self) -> BrainInfo {
        BrainInfo {
            provider: self.config.provider.clone(),
            model: self.config.model.clone(),
            // A server's loaded context is only known per request (D-109): the profile's cap
            // is the most a request will use, and without one it isn't known.
            context_window: if self.config.read_context {
                self.config.profile.context_window
            } else {
                Some(self.config.context_window)
            },
        }
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        let model = context.model.clone().unwrap_or_else(|| self.config.model.clone());
        let endpoint = self.endpoint(&context.account).await?;
        let window = if self.config.read_context {
            self.server_context(&endpoint, &model)
                .await
                .window(self.config.profile.context_window, self.config.context_window)
                .ok_or_else(|| {
                    BrainError::Provider(format!(
                        "`{model}` isn't loaded on the server, so the context it will get isn't known; load it \
                         (LM Studio: load the model; Ollama: run it once), or set its context window in its \
                         profile (/connect, then e) to what the server loads it at"
                    ))
                })?
        } else {
            self.config.context_window
        };
        let (body, map) = self.body(&context, &model, window)?;
        let body = serde_json::to_vec(&body)
            .map_err(|err| BrainError::Other(format!("could not encode the request: {err}")))?;
        // No session yet (the controller builds one with an empty id): no header, since Go
        // answers an empty `x-opencode-session` with 400.
        let session = self
            .config
            .session_header
            .filter(|_| !context.session.as_str().is_empty())
            .map(|name| (name, context.session.as_str()));
        // A rate limit that clears in seconds (OpenRouter's free models upstream, a burst) is
        // waited out a few times before the step fails; a used-up quota is not.
        let mut tries = 0;
        let mut waited = Duration::ZERO;
        let response = loop {
            let response = self.send(&endpoint, Method::Post, "chat/completions", Some(body.clone()), session).await?;
            if response.status == 200 {
                break response;
            }
            let status = response.status;
            let asked = response.retry_after.as_deref().and_then(errors::parse_retry_after);
            let err = errors::explain_no_tools(error_response(response, &endpoint).await, &model);
            let wait = RATE_WAITS.get(tries).copied().map(|backoff| asked.map_or(backoff, Duration::from_millis));
            match wait {
                Some(wait) if status == 429 && !errors::is_quota(&err) && waited + wait <= MAX_RATE_WAIT => {
                    tokio::time::sleep(wait).await;
                    waited += wait;
                    tries += 1;
                }
                _ if status == 429 && tries > 0 => {
                    let tried = tries + 1;
                    return Err(match err {
                        BrainError::Provider(why) => BrainError::Provider(format!("{why} (tried {tried} times)")),
                        BrainError::RateLimited { .. } => BrainError::Provider(format!(
                            "rate limited (HTTP 429), tried {tried} times; try again in a moment, or pick another \
                             model with /model"
                        )),
                        other => other,
                    });
                }
                _ => return Err(err),
            }
        };
        let key = endpoint.key.clone().unwrap_or_default();
        let this_turn = context.messages.iter().rev().take_while(|message| message.role != Role::User);
        let after_tools = this_turn.into_iter().any(|message| message.role == Role::Observation);
        Ok(decode(
            response,
            Decoder::new(map, key, endpoint.local, model, self.config.reports_cost, self.config.quirks.prices)
                .prompted(self.config.profile.tool_mode == ToolMode::Prompted)
                .after_tools(after_tools),
        ))
    }
}

#[cfg(feature = "replay")]
impl OpenAiCompatBrain {
    /// A brain that answers from `replay` instead of the network.
    pub fn replaying(
        credentials: Arc<dyn Credentials>,
        config: OpenAiCompatConfig,
        replay: &crate::providers::common::replay::Replay,
    ) -> Self {
        Self::with_transport(credentials, config, Arc::new(replay.clone()))
    }
}

/// Reads the model list: `{"data": [{"id": …}, …]}`, with tool support and price when present.
fn parse_models(value: &Value) -> Vec<ModelInfo> {
    let Some(data) = value["data"].as_array() else { return Vec::new() };
    data.iter()
        .filter_map(|model| {
            let id = model["id"].as_str()?.to_string();
            let list_has = |field: &str, names: &[&str]| {
                model[field].as_array().map(|items| items.iter().filter_map(Value::as_str).any(|s| names.contains(&s)))
            };
            let supports_tools = list_has("supported_parameters", &["tools"])
                .or_else(|| list_has("capabilities", &["tools", "tool_use"]))
                // Mistral: `capabilities: {function_calling: bool}`.
                .or_else(|| model["capabilities"]["function_calling"].as_bool())
                // OpenCode: `capabilities: {tools: {supported: bool}}`.
                .or_else(|| model["capabilities"]["tools"]["supported"].as_bool());
            // A model that isn't for chat (OpenCode lists decision and embedding models next to
            // the chat ones) can't think for the agent, whatever else it says.
            let supports_tools = if matches!(model["type"].as_str(), Some("embedding" | "embeddings" | "decision")) {
                Some(false)
            } else {
                supports_tools
            };
            // OpenCode Go: a model that trains on the request (`go.training`, blocked by default,
            // and it would get the user's code) is never offered to act. A model outside the
            // plan's usage (`go.monthly_usage` null) is Go's free tier: offered and marked free,
            // though requests to it are retained (docs/accounts-and-providers.md says so).
            let go = &model["go"];
            let go_free = go.is_object() && go["monthly_usage"].is_null();
            let supports_tools =
                if go.is_object() && go["training"] == Value::Bool(true) { Some(false) } else { supports_tools };
            let price = |field: &str| model["pricing"][field].as_str().and_then(|p| p.parse::<f64>().ok());
            let free = if id.ends_with(":free") || go_free {
                Some(true)
            } else {
                match (price("prompt"), price("completion")) {
                    (Some(prompt), Some(completion)) => Some(prompt == 0.0 && completion == 0.0),
                    _ => None,
                }
            };
            Some(ModelInfo { id, supports_tools, free })
        })
        .collect()
}

/// A model's limits in the words each provider's list uses for them.
fn parse_limits(model: &Value) -> ModelLimits {
    let given = |value: &Value| value.as_u64().filter(|n| *n > 0);
    // OpenRouter lists the model's own size, and the size at the provider it routes to first.
    let top = &model["top_provider"];
    let context = [
        &model["context_length"],     // OpenRouter
        &top["context_length"],       // OpenRouter
        &model["context_window"],     // Groq
        &model["max_context_length"], // Mistral
        &model["max_model_len"],      // vLLM
    ];
    let output = [&model["max_completion_tokens"], &top["max_completion_tokens"]]; // Groq, OpenRouter
    ModelLimits {
        context_window: context.into_iter().filter_map(given).min(),
        max_output_tokens: output.into_iter().filter_map(given).min().map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
    }
}

async fn read_body(mut body: futures::stream::BoxStream<'static, Result<bytes::Bytes, String>>) -> Vec<u8> {
    let mut bytes = Vec::new();
    while let Some(Ok(chunk)) = body.next().await {
        bytes.extend_from_slice(&chunk);
        if bytes.len() >= 8 * 1024 * 1024 {
            break;
        }
    }
    bytes
}

/// Reads (a bounded amount of) an error body and maps it.
async fn error_response(response: Response, endpoint: &Endpoint) -> BrainError {
    let Response { status, retry_after, mut body } = response;
    let mut bytes = Vec::new();
    while let Some(Ok(chunk)) = body.next().await {
        bytes.extend_from_slice(&chunk);
        if bytes.len() >= MAX_ERROR_BODY {
            break;
        }
    }
    errors::from_status(status, retry_after.as_deref(), &bytes, endpoint.key.as_deref().unwrap_or_default())
}

/// The response body as a stream of brain events. The first `Err` ends it.
fn decode(response: Response, decoder: Decoder) -> BrainStream {
    struct State {
        body: futures::stream::BoxStream<'static, Result<bytes::Bytes, String>>,
        parser: SseParser,
        decoder: Decoder,
        queue: VecDeque<Result<BrainEvent, BrainError>>,
        done: bool,
    }
    let state =
        State { body: response.body, parser: SseParser::default(), decoder, queue: VecDeque::new(), done: false };
    Box::pin(futures::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.queue.pop_front() {
                if item.is_err() {
                    state.done = true;
                    state.queue.clear();
                }
                return Some((item, state));
            }
            if state.done {
                return None;
            }
            match state.body.next().await {
                Some(Ok(chunk)) => match state.parser.push(&chunk) {
                    Ok(events) => {
                        for event in events {
                            state.queue.extend(state.decoder.on_event(&event.data));
                        }
                        if state.decoder.finished() {
                            state.done = true;
                        }
                    }
                    Err(why) => {
                        state.queue.push_back(Err(BrainError::Provider(format!("malformed response stream: {why}"))))
                    }
                },
                Some(Err(err)) => state.queue.push_back(Err(BrainError::Network(err))),
                // Some servers end the stream without `[DONE]`; a finished choice is enough.
                None => {
                    state.queue.extend(state.decoder.on_end());
                    state.done = true;
                }
            }
        }
    }))
}
