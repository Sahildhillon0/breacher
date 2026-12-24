//! [`AnthropicBrain`]: Claude through the Messages API, over HTTP with streaming and tool use:
//! from the Claude API with a key, or through a cloud ([`AnthropicRoute`]: Amazon Bedrock, Google
//! Vertex AI, Microsoft Foundry) with the account's cloud session (D-115).

mod errors;
mod pricing;
mod request;
mod stream;

#[cfg(test)]
mod cloud_tests;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use breacher_contracts::{
    AccountRef, Brain, BrainError, BrainEvent, BrainInfo, BrainStream, CloudSession, Context, Credential, Credentials,
    CredentialsError, ProviderId, Secret,
};

use self::stream::Decoder;
use crate::providers::common::cloud::{self, check_azure_endpoint, check_id, vertex_host};
use crate::providers::common::eventstream;
use crate::providers::common::history;
use crate::providers::common::sigv4;
use crate::providers::common::sse::{SseEvent, SseParser, read_body};
use crate::providers::common::tools;
use crate::providers::common::transport::{Http, Method, Request, Response, Transport, header};
use crate::providers::common::trim;
use crate::providers::common::{percent_encode, scrub};
use crate::providers::openai_compat::ModelInfo;

/// The model used when neither the config nor the context names one: the current Sonnet.
pub const DEFAULT_MODEL: &str = "claude-sonnet-5-5";
/// The Claude API.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// The API version sent with every request.
const API_VERSION: &str = "2026-10-21";
/// Beta that enables `fallbacks: "default"`.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Models that accept `fallbacks: "default"` on the Claude API.
const FALLBACK_MODELS: &[&str] = &["claude-sonnet-5-5", "claude-opus-5-5", "claude-opus-5", "claude-fable-5-1"];
/// The most of an error response body that is read.
const MAX_ERROR_BODY: usize = 64 * 1024;
/// The Messages API version Bedrock takes in the body; models up to 4.6 refuse newer ones there.
const BEDROCK_VERSION: &str = "bedrock-2023-05-31";
/// The one Vertex AI takes in the body.
const VERTEX_VERSION: &str = "vertex-2023-10-16";
/// The `anthropic-version` Microsoft Foundry documents (and defaults to).
const FOUNDRY_VERSION: &str = "2023-06-01";

/// The betas Claude Code sends with a sign-in, in its order: the OAuth marker, the
/// Claude Code feature set and interleaved thinking.
const OAUTH_BETAS: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14";
/// The `anthropic-version` Claude Code sends with a sign-in (the API's date is for keys).
const OAUTH_API_VERSION: &str = "2023-06-01";
/// The identity Claude Code puts first in `system`; a subscription sign-in is accepted only
/// with it there, the caller's instructions following as the next block.
const OAUTH_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
/// The User-Agent the Messages API expects from an OAuth sign-in (Claude Code's).
const OAUTH_USER_AGENT: &str = "claude-cli/2.1.325 (external, cli)";

/// Where Claude is reached (D-115).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AnthropicRoute {
    /// The Claude API, with an API key.
    #[default]
    Direct,
    /// Amazon Bedrock (`InvokeModelWithResponseStream`), signed with the account's AWS keys.
    /// The model is a Bedrock model or inference profile id (`global.anthropic.claude-…`).
    Bedrock {
        /// The AWS region, e.g. `us-east-1`.
        region: String,
    },
    /// Google Vertex AI (`streamRawPredict`), with the account's gcloud token.
    Vertex {
        /// The Google Cloud project id.
        project: String,
        /// `global`, `us`, `eu` or a region.
        location: String,
    },
    /// Microsoft Foundry (`/anthropic/v1/messages`), with the account's Entra ID token. The
    /// model is the deployment's name.
    Foundry {
        /// `https://<resource>.services.ai.azure.com`.
        endpoint: String,
    },
}

/// How a request is authorised.
enum Auth {
    Key(Secret),
    /// An OAuth access token from a sign-in (D-136), sent as a Bearer token.
    SignIn(Secret),
    Cloud(CloudSession),
}

impl Auth {
    /// What to scrub from text that came back.
    fn secret(&self) -> String {
        match self {
            Self::Key(key) | Self::SignIn(key) => key.expose().to_string(),
            Self::Cloud(session) => cloud::travelling_secret(session),
        }
    }
}

/// How much the model thinks and spends per step (`output_config.effort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    /// Least thinking; fine for chat.
    Low,
    /// A good start for multi-step tool use.
    Medium,
    /// The default on Claude Sonnet 5.5.
    High,
    /// More than `High`.
    XHigh,
    /// The most.
    Max,
}

impl Effort {
    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Settings for [`AnthropicBrain`]. The harness fills them from its config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicConfig {
    /// The default model; a context's `model` overrides it.
    pub model: String,
    /// Output token cap per step; a context can ask for less, never more.
    pub max_output_tokens: u32,
    /// API base URL, without a trailing slash.
    pub base_url: String,
    /// The model's context window in tokens; trimming keeps requests well inside it.
    pub context_window: u64,
    /// Ask the API to cache the request prefix (system, tools, history).
    pub prompt_caching: bool,
    /// Opt into server-side refusal fallbacks (`fallbacks: "default"`) on models that support
    /// them. Claude API only: turn it off for other endpoints.
    pub refusal_fallback: bool,
    /// Effort level; `None` leaves the model's default.
    pub effort: Option<Effort>,
    /// Where Claude is reached.
    pub route: AnthropicRoute,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            max_output_tokens: 64_000,
            base_url: DEFAULT_BASE_URL.to_string(),
            context_window: 1_000_000,
            prompt_caching: true,
            refusal_fallback: true,
            effort: None,
            route: AnthropicRoute::Direct,
        }
    }
}

impl AnthropicConfig {
    /// Claude on a cloud: no refusal fallbacks (the Claude API's alone) and no automatic prompt
    /// caching (not documented on the clouds' Messages endpoints), and no price (each cloud
    /// prices it its own way).
    fn cloud(route: AnthropicRoute, model: impl Into<String>) -> Self {
        Self { model: model.into(), prompt_caching: false, refusal_fallback: false, route, ..Self::default() }
    }

    /// Claude on Amazon Bedrock in `region`: `model` is a model or inference profile id.
    pub fn bedrock(region: impl Into<String>, model: impl Into<String>) -> Self {
        Self::cloud(AnthropicRoute::Bedrock { region: region.into() }, model)
    }

    /// Claude on Google Vertex AI.
    pub fn vertex(project: impl Into<String>, location: impl Into<String>, model: impl Into<String>) -> Self {
        Self::cloud(AnthropicRoute::Vertex { project: project.into(), location: location.into() }, model)
    }

    /// Claude in Microsoft Foundry: `deployment` is the deployment's name.
    pub fn foundry(endpoint: impl Into<String>, deployment: impl Into<String>) -> Self {
        Self::cloud(AnthropicRoute::Foundry { endpoint: endpoint.into() }, deployment)
    }

    /// The route's settings, checked before they go into a URL.
    fn checked(mut self) -> Result<Self, BrainError> {
        match &mut self.route {
            AnthropicRoute::Direct => {}
            AnthropicRoute::Bedrock { region } => check_id("AWS region", region)?,
            AnthropicRoute::Vertex { project, location } => {
                check_id("Google Cloud project id", project)?;
                check_id("Vertex AI location", location)?;
            }
            AnthropicRoute::Foundry { endpoint } => *endpoint = check_azure_endpoint(endpoint)?,
        }
        Ok(self)
    }
}

/// Claude via the Messages API. Fetches the account's key from [`Credentials`] for every
/// request, so a rotated key is picked up at once and the key never lives longer than a call.
pub struct AnthropicBrain {
    credentials: Arc<dyn Credentials>,
    config: AnthropicConfig,
    transport: Arc<dyn Transport>,
}

impl fmt::Debug for AnthropicBrain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicBrain").field("config", &self.config).finish_non_exhaustive()
    }
}

impl AnthropicBrain {
    /// A brain that talks to the network.
    pub fn new(credentials: Arc<dyn Credentials>, config: AnthropicConfig) -> Result<Self, BrainError> {
        let config = config.checked()?;
        let transport = Http::new().map_err(BrainError::Other)?;
        Ok(Self::with_transport(credentials, config, Arc::new(transport)))
    }

    fn with_transport(
        credentials: Arc<dyn Credentials>,
        config: AnthropicConfig,
        transport: Arc<dyn Transport>,
    ) -> Self {
        let mut config = config;
        config.base_url = config.base_url.trim_end_matches('/').to_string();
        if let AnthropicRoute::Foundry { endpoint } = &mut config.route {
            *endpoint = endpoint.trim_end_matches('/').to_string();
        }
        Self { credentials, config, transport }
    }

    /// A cheap live check that `account` works and can use the configured model. On the Claude
    /// API, the model's entry in the Models API (no tokens are spent). On a cloud, which has no
    /// such API for Claude, a one-token request: the credentials, the region and the model are
    /// all checked, for the price of a few tokens.
    pub async fn verify(&self, account: &AccountRef) -> Result<(), BrainError> {
        if self.config.route == AnthropicRoute::Direct {
            let auth = self.auth(account).await?;
            return self.verify_auth(&auth).await;
        }
        let auth = Auth::Cloud(cloud::session(&*self.credentials, account).await?);
        let body = json!({
            "model": self.config.model,
            "max_tokens": 1,
            "stream": true,
            "messages": [{ "role": "user", "content": "Say OK." }],
        });
        let request = self.request(&auth, &self.config.model, body, false)?;
        let response =
            self.transport.send(request).await.map_err(|err| BrainError::Network(scrub(&err, &auth.secret())))?;
        if response.status == 200 {
            return Ok(());
        }
        Err(error_response(response, &auth.secret()).await)
    }

    /// Like [`AnthropicBrain::verify`], for a key that isn't stored yet (first-run setup checks a
    /// pasted key before saving it).
    pub async fn verify_key(&self, key: &Secret) -> Result<(), BrainError> {
        self.verify_auth(&Auth::Key(key.clone())).await
    }

    /// The models this account can use, from the Claude API's Models list (a free call, like
    /// [`AnthropicBrain::verify`]). A cloud route has no such list for Claude: its model is the
    /// deployment or inference profile the user named.
    pub async fn list_models(&self, account: &AccountRef) -> Result<Vec<ModelInfo>, BrainError> {
        if self.config.route != AnthropicRoute::Direct {
            return Err(BrainError::Other(
                "a cloud account's Claude models aren't listed; its model is the one named when it was added".into(),
            ));
        }
        let auth = self.auth(account).await?;
        let request = Request {
            method: Method::Get,
            url: format!("{}/v1/models?limit=1000", self.config.base_url),
            headers: self.headers(&auth, false)?,
            body: None,
        };
        let response =
            self.transport.send(request).await.map_err(|err| BrainError::Network(scrub(&err, &auth.secret())))?;
        if response.status != 200 {
            return Err(error_response(response, &auth.secret()).await);
        }
        let body = read_body(response.body, MAX_ERROR_BODY).await;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|err| BrainError::Other(format!("the model list couldn't be read: {err}")))?;
        Ok(value["data"]
            .as_array()
            .map(|data| {
                data.iter()
                    .filter_map(|model| model["id"].as_str())
                    .map(|id| ModelInfo { id: id.to_string(), supports_tools: None, free: None })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The same brain (route, transport and credentials) thinking with another model.
    pub fn with_model(&self, model: impl Into<String>) -> Self {
        let mut config = self.config.clone();
        config.model = model.into();
        Self { credentials: self.credentials.clone(), config, transport: self.transport.clone() }
    }

    /// The same brain (route, transport and credentials) sizing its requests against another
    /// context window: the account's profile says what the model really takes.
    pub fn with_context(&self, context_window: u64) -> Self {
        let mut config = self.config.clone();
        config.context_window = context_window;
        Self { credentials: self.credentials.clone(), config, transport: self.transport.clone() }
    }

    async fn verify_auth(&self, auth: &Auth) -> Result<(), BrainError> {
        let url = format!("{}/v1/models/{}", self.config.base_url, self.config.model);
        let headers = self.headers(auth, false)?;
        let response = self
            .transport
            .send(Request { method: Method::Get, url, headers, body: None })
            .await
            .map_err(|err| BrainError::Network(scrub(&err, &auth.secret())))?;
        if response.status == 200 {
            return Ok(());
        }
        Err(error_response(response, &auth.secret()).await)
    }

    /// How `account` authorises this route's requests.
    async fn auth(&self, account: &AccountRef) -> Result<Auth, BrainError> {
        match self.config.route {
            AnthropicRoute::Direct => self.direct(account).await,
            _ => cloud::session(&*self.credentials, account).await.map(Auth::Cloud),
        }
    }

    /// The request for a body built for the Claude API, as this route takes it.
    fn request(&self, auth: &Auth, model: &str, mut body: Value, fallback: bool) -> Result<Request, BrainError> {
        let encode = |body: &Value| {
            serde_json::to_vec(body).map_err(|err| BrainError::Other(format!("could not encode the request: {err}")))
        };
        match (&self.config.route, auth) {
            (AnthropicRoute::Direct, auth @ (Auth::Key(_) | Auth::SignIn(_))) => {
                let url = match auth {
                    // A sign-in is only served on the beta route (D-136).
                    Auth::SignIn(_) => format!("{}/v1/messages?beta=true", self.config.base_url),
                    _ => format!("{}/v1/messages", self.config.base_url),
                };
                if matches!(auth, Auth::SignIn(_)) {
                    // Claude Code's identity comes first; a subscription login without it is
                    // refused.
                    if let Some(system) = body.get_mut("system").and_then(Value::as_array_mut) {
                        system.insert(0, json!({ "type": "text", "text": OAUTH_IDENTITY }));
                    }
                }
                Ok(Request {
                    method: Method::Post,
                    url,
                    headers: self.headers(auth, fallback)?,
                    body: Some(encode(&body)?),
                })
            }
            (
                AnthropicRoute::Bedrock { region },
                Auth::Cloud(CloudSession::Aws { access_key_id, secret_access_key, session_token, .. }),
            ) => {
                // The model is in the path and the endpoint streams: neither goes in the body.
                if let Some(fields) = body.as_object_mut() {
                    fields.remove("model");
                    fields.remove("stream");
                    fields.insert("anthropic_version".into(), json!(BEDROCK_VERSION));
                }
                let body = encode(&body)?;
                let url = format!(
                    "https://bedrock-runtime.{region}.amazonaws.com/model/{}/invoke-with-response-stream",
                    percent_encode(model)
                );
                let fixed = [("content-type", "application/json"), ("accept", "application/vnd.amazon.eventstream")];
                let keys = sigv4::Keys {
                    access_key_id: access_key_id.expose(),
                    secret_access_key: secret_access_key.expose(),
                    session_token: session_token.as_ref().map(Secret::expose),
                };
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                let signer = sigv4::Signer { keys, region, service: "bedrock", unix_seconds: now.as_secs() };
                let signed = sigv4::sign(&signer, "POST", &url, &fixed, &body).map_err(BrainError::Other)?;
                let mut headers = HeaderMap::new();
                for (name, value) in fixed {
                    header(&mut headers, name, value, false).map_err(BrainError::Other)?;
                }
                for (name, value) in &signed {
                    let name: &'static str = match name.as_str() {
                        "authorization" => "authorization",
                        "x-amz-security-token" => "x-amz-security-token",
                        _ => "x-amz-date",
                    };
                    header(&mut headers, name, value, name != "x-amz-date").map_err(BrainError::Auth)?;
                }
                Ok(Request { method: Method::Post, url, headers, body: Some(body) })
            }
            (AnthropicRoute::Vertex { project, location }, Auth::Cloud(session)) => {
                if let Some(fields) = body.as_object_mut() {
                    fields.remove("model");
                    fields.insert("anthropic_version".into(), json!(VERTEX_VERSION));
                }
                let model = percent_encode(model).replace("%40", "@");
                let url = format!(
                    "https://{}/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:streamRawPredict",
                    vertex_host(location)
                );
                Ok(Request {
                    method: Method::Post,
                    url,
                    headers: bearer_headers(session, None)?,
                    body: Some(encode(&body)?),
                })
            }
            (AnthropicRoute::Foundry { endpoint }, Auth::Cloud(session)) => Ok(Request {
                method: Method::Post,
                url: format!("{endpoint}/anthropic/v1/messages"),
                headers: bearer_headers(session, Some(FOUNDRY_VERSION))?,
                body: Some(encode(&body)?),
            }),
            (AnthropicRoute::Bedrock { .. }, _) => {
                Err(BrainError::Auth("Bedrock needs AWS keys, and the account gave something else".into()))
            }
            _ => Err(BrainError::Auth("this route and the account's credentials don't match".into())),
        }
    }

    /// The account's key or OAuth token, for the Claude API.
    async fn direct(&self, account: &AccountRef) -> Result<Auth, BrainError> {
        if account.provider != ProviderId::new(request::PROVIDER) {
            return Err(BrainError::Auth(format!("`{account}` is not an Anthropic account")));
        }
        match self.credentials.get(account).await {
            Ok(Credential::ApiKey(key)) => Ok(Auth::Key(key)),
            // A sign-in (D-136): a Claude subscription's access token, renewed by accounts.
            Ok(Credential::BearerToken { token, .. }) => Ok(Auth::SignIn(token)),
            Ok(other) => Err(BrainError::Auth(format!(
                "`{account}` uses {:?} sign-in, which the Anthropic brain doesn't support",
                other.method()
            ))),
            Err(
                err @ (CredentialsError::NotFound(_) | CredentialsError::Expired(_) | CredentialsError::Invalid(_)),
            ) => Err(BrainError::Auth(err.to_string())),
            Err(err) => Err(BrainError::Other(err.to_string())),
        }
    }

    fn headers(&self, auth: &Auth, fallback: bool) -> Result<HeaderMap, BrainError> {
        let mut headers = HeaderMap::new();
        let set = |headers: &mut HeaderMap, name, value: &str, sensitive| {
            header(headers, name, value, sensitive).map_err(BrainError::Auth)
        };
        match auth {
            Auth::Key(key) => set(&mut headers, "x-api-key", key.expose(), true)?,
            Auth::SignIn(token) => {
                set(&mut headers, "authorization", &format!("Bearer {}", token.expose()), true)?;
                let beta = if fallback { format!("{OAUTH_BETAS},{FALLBACK_BETA}") } else { OAUTH_BETAS.to_string() };
                set(&mut headers, "anthropic-beta", &beta, false)?;
                set(&mut headers, "user-agent", OAUTH_USER_AGENT, false)?;
                set(&mut headers, "x-app", "cli", false)?;
            }
            Auth::Cloud(_) => {
                return Err(BrainError::Auth("a cloud session doesn't go to the Claude API".into()));
            }
        }
        let version = if matches!(auth, Auth::SignIn(_)) { OAUTH_API_VERSION } else { API_VERSION };
        set(&mut headers, "anthropic-version", version, false)?;
        set(&mut headers, "content-type", "application/json", false)?;
        if fallback && !matches!(auth, Auth::SignIn(_)) {
            set(&mut headers, "anthropic-beta", FALLBACK_BETA, false)?;
        }
        Ok(headers)
    }

    /// The request body for a context.
    fn body(&self, context: &Context, model: &str, fallback: bool) -> Result<(Value, tools::ToolMap), BrainError> {
        let (tool_definitions, map) = tools::build(context);
        let system = history::system(&context.instructions, &context.primer);
        // The config's cap is also the most a context may ask for: some models (Haiku 4.5) take no
        // more than its 64,000, and refuse a request that asks for more.
        let cap = self.config.max_output_tokens;
        let max_tokens = context.limits.max_output_tokens.map_or(cap, |asked| asked.min(cap));
        let tools_value = Value::Array(tool_definitions);
        let fixed = trim::estimate(&json!(system)) + trim::estimate(&tools_value);
        // Room for the answer, plus a tenth of the window as margin for the estimate.
        let budget = self
            .config
            .context_window
            .saturating_sub(u64::from(max_tokens))
            .saturating_sub(self.config.context_window / 10)
            .saturating_sub(fixed);
        let fitted = trim::fit(&context.messages, Some(request::PROVIDER), budget, self.config.context_window)?;
        let trimmed = fitted.trimmed;
        let messages = request::messages(&fitted.messages, !trimmed, trimmed);

        let mut body = json!({
            "model": model,
            "max_tokens": max_tokens,
            "stream": true,
            "system": [{ "type": "text", "text": system }],
            "messages": messages,
        });
        if tools_value.as_array().is_some_and(|t| !t.is_empty()) {
            body["tools"] = tools_value;
        }
        if self.config.prompt_caching {
            body["cache_control"] = json!({ "type": "ephemeral" });
            // The one above moves with the conversation's end. This one stays after the tools and
            // the system prompt, so a new session, or one just trimmed, still reads those.
            body["system"][0]["cache_control"] = json!({ "type": "ephemeral" });
        }
        if fallback {
            body["fallbacks"] = json!("default");
        }
        if thinks_unasked(model) {
            // These think whether asked or not, and leave the text empty unless asked for it.
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
        }
        if let Some(effort) = self.config.effort {
            body["output_config"] = json!({ "effort": effort.as_str() });
        }
        Ok((body, map))
    }

    fn uses_fallback(&self, model: &str) -> bool {
        self.config.refusal_fallback && FALLBACK_MODELS.contains(&model)
    }
}

#[async_trait]
impl Brain for AnthropicBrain {
    fn describe(&self) -> BrainInfo {
        BrainInfo {
            provider: ProviderId::new(request::PROVIDER),
            model: self.config.model.clone(),
            context_window: Some(self.config.context_window),
        }
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        let model = context.model.clone().unwrap_or_else(|| self.config.model.clone());
        let auth = self.auth(&context.account).await?;
        // Refusal fallbacks are the Claude API's own; a sign-in sends what Claude Code sends.
        let fallback = self.uses_fallback(&model) && !matches!(auth, Auth::SignIn(_));
        let secret = auth.secret();
        let (body, map) = self.body(&context, &model, fallback)?;
        let request = self.request(&auth, &model, body, fallback)?;
        let response = self.transport.send(request).await.map_err(|err| BrainError::Network(scrub(&err, &secret)))?;
        if response.status != 200 {
            return Err(error_response(response, &secret).await);
        }
        let decoder = Decoder::new(map, model, secret.clone());
        Ok(match &self.config.route {
            AnthropicRoute::Direct => decode(response, decoder, Framing::Sse),
            AnthropicRoute::Bedrock { .. } => decode(response, decoder.unpriced(), Framing::EventStream(secret)),
            AnthropicRoute::Vertex { .. } | AnthropicRoute::Foundry { .. } => {
                decode(response, decoder.unpriced(), Framing::Sse)
            }
        })
    }
}

/// Whether `model` (a cloud's id for it included) thinks when the request doesn't say. Asking
/// these for a summary changes only what is shown (D-204); older models would start thinking, or
/// refuse the request.
fn thinks_unasked(model: &str) -> bool {
    const FAMILIES: [&str; 5] =
        ["claude-fable-5", "claude-mythos-5", "claude-opus-5", "claude-sonnet-5", "claude-haiku-5"];
    model.find("claude-").is_some_and(|at| FAMILIES.iter().any(|family| model[at..].starts_with(family)))
}

/// Reads (a bounded amount of) an error body and maps it.
async fn error_response(response: Response, key: &str) -> BrainError {
    let Response { status, retry_after, mut body } = response;
    let mut bytes = Vec::new();
    while let Some(Ok(chunk)) = body.next().await {
        bytes.extend_from_slice(&chunk);
        if bytes.len() >= MAX_ERROR_BODY {
            break;
        }
    }
    errors::from_status(status, retry_after.as_deref(), &bytes, key)
}

/// A cloud's request headers: its bearer token, JSON, and `anthropic-version` where it goes in a
/// header.
fn bearer_headers(session: &CloudSession, version: Option<&str>) -> Result<HeaderMap, BrainError> {
    let mut headers = HeaderMap::new();
    header(&mut headers, "authorization", &format!("Bearer {}", cloud::bearer(session)?), true)
        .map_err(BrainError::Auth)?;
    header(&mut headers, "content-type", "application/json", false).map_err(BrainError::Other)?;
    if let Some(version) = version {
        header(&mut headers, "anthropic-version", version, false).map_err(BrainError::Other)?;
    }
    Ok(headers)
}

/// How the response's events are framed.
enum Framing {
    /// Server-sent events: the Claude API, Vertex AI, Foundry.
    Sse,
    /// AWS event stream (Bedrock), each chunk an event's JSON in base64; with the secret to
    /// scrub from an exception's message.
    EventStream(String),
}

/// Bedrock's event stream message → the Claude API's event, or the error it carries.
fn bedrock_event(message: &eventstream::Message, secret: &str) -> Result<Option<SseEvent>, BrainError> {
    use base64::Engine;
    let said = || {
        let value: Value = serde_json::from_slice(&message.payload).unwrap_or(Value::Null);
        scrub(value["message"].as_str().or(message.header(":error-message")).unwrap_or("no message"), secret)
    };
    match message.header(":message-type") {
        Some("event") if message.header(":event-type") == Some("chunk") => {
            let malformed = || BrainError::Provider("malformed response stream: a Bedrock chunk can't be read".into());
            let value: Value = serde_json::from_slice(&message.payload).map_err(|_| malformed())?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(value["bytes"].as_str().ok_or_else(malformed)?)
                .map_err(|_| malformed())?;
            let data = String::from_utf8(bytes).map_err(|_| malformed())?;
            let event =
                serde_json::from_str::<Value>(&data).map_err(|_| malformed())?["type"].as_str().map(str::to_string);
            Ok(Some(SseEvent { event, data }))
        }
        Some("event") => Ok(None),
        Some("exception") => Err(match message.header(":exception-type").unwrap_or("exception") {
            "throttlingException" => BrainError::RateLimited { retry_after_ms: None },
            kind => BrainError::Provider(format!("Bedrock {kind}: {}", said())),
        }),
        _ => Err(BrainError::Provider(format!(
            "Bedrock error {}: {}",
            message.header(":error-code").unwrap_or("unknown"),
            said()
        ))),
    }
}

/// The response body as a stream of brain events. The first `Err` ends it.
fn decode(response: Response, decoder: Decoder, framing: Framing) -> BrainStream {
    struct State {
        body: futures::stream::BoxStream<'static, Result<bytes::Bytes, String>>,
        parser: SseParser,
        frames: Option<(eventstream::Parser, String)>,
        decoder: Decoder,
        queue: VecDeque<Result<BrainEvent, BrainError>>,
        done: bool,
    }
    let frames = match framing {
        Framing::Sse => None,
        Framing::EventStream(secret) => Some((eventstream::Parser::default(), secret)),
    };
    let state = State {
        body: response.body,
        parser: SseParser::default(),
        frames,
        decoder,
        queue: VecDeque::new(),
        done: false,
    };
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
                Some(Ok(chunk)) if state.frames.is_some() => {
                    let (frames, secret) = state.frames.as_mut().expect("checked");
                    match frames.push(&chunk) {
                        Ok(messages) => {
                            for message in &messages {
                                match bedrock_event(message, secret) {
                                    Ok(Some(event)) => state.queue.extend(state.decoder.on_event(event)),
                                    Ok(None) => {}
                                    Err(err) => state.queue.push_back(Err(err)),
                                }
                            }
                            if state.decoder.finished() {
                                state.done = true;
                            }
                        }
                        Err(why) => state
                            .queue
                            .push_back(Err(BrainError::Provider(format!("malformed response stream: {why}")))),
                    }
                }
                Some(Ok(chunk)) => match state.parser.push(&chunk) {
                    Ok(events) => {
                        for event in events {
                            state.queue.extend(state.decoder.on_event(event));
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
                None => {
                    state.queue.push_back(Err(BrainError::Network(
                        "the response stream ended before the message finished".into(),
                    )));
                }
            }
        }
    }))
}

#[cfg(feature = "replay")]
impl AnthropicBrain {
    /// A brain that answers from `replay` instead of the network.
    pub fn replaying(
        credentials: Arc<dyn Credentials>,
        config: AnthropicConfig,
        replay: &crate::providers::common::replay::Replay,
    ) -> Self {
        Self::with_transport(credentials, config, Arc::new(replay.clone()))
    }
}
