//! [`GeminiBrain`]: Google's Gemini models through the native Gemini API (`generateContent`),
//! with streaming, tool calls and thought signatures (D-099).
//!
//! The key goes in the `x-goog-api-key` header, never in the URL (`?key=`), because URLs end up
//! in error messages and logs. References: aistudio.google.com/api-reference/generate-content,
//! /docs/function-calling, /docs/thought-signatures and /docs/api-errors (read 2026-12-02).

mod errors;
mod pricing;
mod request;
mod stream;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use breacher_contracts::{
    AccountRef, Brain, BrainError, BrainEvent, BrainInfo, BrainStream, Context, Credential, Credentials,
    CredentialsError, ProviderId,
};

use self::stream::{Decoder, Items};
use crate::providers::common::cloud::{self, check_id, vertex_host};
use crate::providers::common::sse::{Decode, SseEvent, decode, read_body};
use crate::providers::common::transport::{Http, Method, Request, Response, Transport, header};
use crate::providers::common::{history, percent_encode, scrub, tools, trim};
use crate::providers::openai_compat::ModelInfo;

/// The provider id of Gemini accounts, and of the reasoning Gemini sends back (signatures).
pub const PROVIDER: &str = "gemini";
/// The provider id of Gemini through Vertex AI (D-115), whose reasoning is its own.
pub const VERTEX: &str = "vertex";
/// The Gemini API.
pub const GEMINI_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
/// The most of an error response body that is read.
const MAX_ERROR_BODY: usize = 64 * 1024;
/// Model list pages read at most (a page holds up to 1,000).
const MAX_PAGES: usize = 10;

/// Settings for [`GeminiBrain`]. The harness fills them from its config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiConfig {
    /// The model id, as the model list names it (`gemini-3.8-flash`); a context's `model`
    /// overrides it.
    pub model: String,
    /// API base URL, ending in the version (`…/v1beta`).
    pub base_url: String,
    /// Output token cap per step (thinking included), unless the context sets one.
    pub max_output_tokens: u32,
    /// The model's context window in tokens; trimming keeps requests well inside it.
    pub context_window: u64,
    /// Through Vertex AI with the account's gcloud token (D-115), or `None` for the Gemini API
    /// with a key.
    pub vertex: Option<VertexRoute>,
}

/// Where on Vertex AI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VertexRoute {
    /// The Google Cloud project id.
    pub project: String,
    /// `global`, `us`, `eu` or a region.
    pub location: String,
}

impl GeminiConfig {
    /// The Gemini API with `model`: 1M-token window, 16k output.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            base_url: GEMINI_URL.into(),
            max_output_tokens: 16_384,
            context_window: 1_048_576,
            vertex: None,
        }
    }

    /// Gemini on Vertex AI: `v1beta1`, the version with function-call ids, which the history's
    /// calls and results are matched by.
    pub fn vertex(project: impl Into<String>, location: impl Into<String>, model: impl Into<String>) -> Self {
        let route = VertexRoute { project: project.into(), location: location.into() };
        let base_url = format!(
            "https://{}/v1beta1/projects/{}/locations/{}/publishers/google",
            vertex_host(&route.location),
            route.project,
            route.location
        );
        Self { base_url, vertex: Some(route), ..Self::new(model) }
    }
}

/// How a request is authorised: the Gemini API's key header, or a Vertex AI bearer token.
struct Auth {
    header: &'static str,
    value: String,
    secret: String,
}

/// Gemini through its native API. Fetches the account's key on every request.
pub struct GeminiBrain {
    credentials: Arc<dyn Credentials>,
    config: GeminiConfig,
    transport: Arc<dyn Transport>,
}

impl fmt::Debug for GeminiBrain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiBrain").field("config", &self.config).finish_non_exhaustive()
    }
}

impl GeminiBrain {
    /// A brain that talks to the network.
    pub fn new(credentials: Arc<dyn Credentials>, config: GeminiConfig) -> Result<Self, BrainError> {
        if let Some(route) = &config.vertex {
            check_id("Google Cloud project id", &route.project)?;
            check_id("Vertex AI location", &route.location)?;
        }
        let transport = Http::new().map_err(BrainError::Other)?;
        Ok(Self::with_transport(credentials, config, Arc::new(transport)))
    }

    fn with_transport(credentials: Arc<dyn Credentials>, config: GeminiConfig, transport: Arc<dyn Transport>) -> Self {
        let config = GeminiConfig { base_url: config.base_url.trim_end_matches('/').to_string(), ..config };
        Self { credentials, config, transport }
    }

    /// The models the key can use for chat (`generateContent`), from `GET /models`. Listing
    /// generates nothing, so it is also the free check of a key.
    pub async fn list_models(&self, account: &AccountRef) -> Result<Vec<ModelInfo>, BrainError> {
        if self.config.vertex.is_some() {
            return Err(BrainError::Provider(
                "Vertex AI has no list of the models a project can use: type the model's id".into(),
            ));
        }
        let auth = self.auth(account).await?;
        let mut models = Vec::new();
        let mut page: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut path = "models?pageSize=1000".to_string();
            if let Some(token) = &page {
                path.push_str(&format!("&pageToken={}", percent_encode(token)));
            }
            let response = self.send(&auth, Method::Get, &path, None).await?;
            if response.status != 200 {
                return Err(error_response(response, &auth.secret).await);
            }
            let body = read_body(response.body, 8 * 1024 * 1024).await;
            let value: Value = serde_json::from_slice(&body)
                .map_err(|_| BrainError::Provider("Gemini's model list is not valid JSON".into()))?;
            models.extend(parse_models(&value));
            match value["nextPageToken"].as_str().filter(|t| !t.is_empty()) {
                Some(token) => page = Some(token.to_string()),
                None => break,
            }
        }
        Ok(models)
    }

    /// A live check. The Gemini API's is free: the key works, and the configured model is
    /// offered. Vertex AI has no such list, so there it is a one-token request, which checks the
    /// credentials, the project, the location and the model for the price of a few tokens.
    pub async fn verify(&self, account: &AccountRef) -> Result<(), BrainError> {
        if self.config.vertex.is_some() {
            check_model(&self.config.model)?;
            let auth = self.auth(account).await?;
            let body = json!({
                "contents": [{ "role": "user", "parts": [{ "text": "Say OK." }] }],
                "generationConfig": { "maxOutputTokens": 1 },
            });
            let body = serde_json::to_vec(&body).map_err(|err| BrainError::Other(err.to_string()))?;
            let path = format!("models/{}:generateContent", self.config.model);
            let response = self.send(&auth, Method::Post, &path, Some(body)).await?;
            if response.status == 200 {
                return Ok(());
            }
            return Err(error_response(response, &auth.secret).await);
        }
        let models = self.list_models(account).await?;
        if models.iter().any(|m| m.id == self.config.model) {
            return Ok(());
        }
        let available: Vec<&str> = models.iter().map(|m| m.id.as_str()).take(10).collect();
        Err(BrainError::Provider(format!(
            "Gemini doesn't offer the model `{}`; it offers: {}",
            self.config.model,
            if available.is_empty() { "none".to_string() } else { available.join(", ") }
        )))
    }

    /// How `account` authorises requests on this route.
    async fn auth(&self, account: &AccountRef) -> Result<Auth, BrainError> {
        if self.config.vertex.is_some() {
            let token = cloud::bearer(&cloud::session(&*self.credentials, account).await?)?;
            return Ok(Auth { header: "authorization", value: format!("Bearer {token}"), secret: token });
        }
        let key = self.key(account).await?;
        Ok(Auth { header: "x-goog-api-key", value: key.clone(), secret: key })
    }

    async fn key(&self, account: &AccountRef) -> Result<String, BrainError> {
        if account.provider.as_str() != PROVIDER {
            return Err(BrainError::Auth(format!("`{account}` is not a Gemini account")));
        }
        match self.credentials.get(account).await {
            Ok(Credential::ApiKey(key)) => Ok(key.expose().to_string()),
            Ok(other) => Err(BrainError::Auth(format!(
                "`{account}` uses {:?}; the Gemini API takes an API key (Vertex AI accounts use their own route)",
                other.method()
            ))),
            Err(
                err @ (CredentialsError::NotFound(_) | CredentialsError::Expired(_) | CredentialsError::Invalid(_)),
            ) => Err(BrainError::Auth(err.to_string())),
            Err(err) => Err(BrainError::Other(err.to_string())),
        }
    }

    async fn send(
        &self,
        auth: &Auth,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Response, BrainError> {
        let mut headers = HeaderMap::new();
        // In a header, never in the URL: URLs end up in messages and logs.
        header(&mut headers, auth.header, &auth.value, true).map_err(BrainError::Auth)?;
        if body.is_some() {
            header(&mut headers, "content-type", "application/json", false).map_err(BrainError::Other)?;
        }
        let url = format!("{}/{path}", self.config.base_url);
        self.transport
            .send(Request { method, url, headers, body })
            .await
            .map_err(|err| BrainError::Network(format!("couldn't reach Gemini: {}", scrub(&err, &auth.secret))))
    }

    /// The request body for a context.
    fn body(&self, context: &Context) -> Result<(Value, tools::ToolMap), BrainError> {
        let (definitions, map) = tools::build(context);
        let declarations: Vec<Value> = definitions.iter().map(request::declaration).collect();
        let system = history::system(&context.instructions, &context.primer);
        let max_tokens = context.limits.max_output_tokens.unwrap_or(self.config.max_output_tokens);
        let fixed = trim::estimate(&json!(system)) + trim::estimate(&Value::Array(declarations.clone()));
        let budget = self
            .config
            .context_window
            .saturating_sub(u64::from(max_tokens))
            .saturating_sub(self.config.context_window / 10)
            .saturating_sub(fixed);
        let fitted = trim::fit(&context.messages, Some(self.own()), budget, self.config.context_window)?;
        let mut body = json!({
            "contents": request::contents(&fitted.messages, fitted.trimmed, self.own()),
            "systemInstruction": { "parts": [{ "text": system }] },
            "generationConfig": { "maxOutputTokens": max_tokens },
        });
        if !declarations.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": declarations }]);
        }
        Ok((body, map))
    }
}

impl GeminiBrain {
    /// Whose reasoning this brain makes and sends back.
    fn own(&self) -> &'static str {
        if self.config.vertex.is_some() { VERTEX } else { PROVIDER }
    }
}

/// A model id is a URL path segment: letters, digits, `.`, `-`, `_` only.
fn check_model(model: &str) -> Result<(), BrainError> {
    let ok = !model.is_empty()
        && model.len() <= 128
        && model.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if ok { Ok(()) } else { Err(BrainError::Provider(format!("`{}` is not a Gemini model id", model.escape_debug()))) }
}

#[async_trait]
impl Brain for GeminiBrain {
    fn describe(&self) -> BrainInfo {
        BrainInfo {
            provider: ProviderId::new(self.own()),
            model: self.config.model.clone(),
            context_window: Some(self.config.context_window),
        }
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        let model = context.model.clone().unwrap_or_else(|| self.config.model.clone());
        let model = model.strip_prefix("models/").unwrap_or(&model).to_string();
        check_model(&model)?;
        let auth = self.auth(&context.account).await?;
        let (body, map) = self.body(&context)?;
        let body = serde_json::to_vec(&body)
            .map_err(|err| BrainError::Other(format!("could not encode the request: {err}")))?;
        let path = format!("models/{model}:streamGenerateContent?alt=sse");
        let response = self.send(&auth, Method::Post, &path, Some(body)).await?;
        if response.status != 200 {
            return Err(error_response(response, &auth.secret).await);
        }
        let decoder = Decoder::new(map, auth.secret, model);
        Ok(decode(response.body, if self.config.vertex.is_some() { decoder.vertex() } else { decoder }))
    }
}

impl Decode for Decoder {
    fn on_event(&mut self, event: &SseEvent) -> Items {
        Decoder::on_event(self, &event.data)
    }
    fn on_end(&mut self) -> Vec<Result<BrainEvent, BrainError>> {
        Decoder::on_end(self)
    }
    fn finished(&self) -> bool {
        Decoder::finished(self)
    }
}

#[cfg(feature = "replay")]
impl GeminiBrain {
    /// A brain that answers from `replay` instead of the network.
    pub fn replaying(
        credentials: Arc<dyn Credentials>,
        config: GeminiConfig,
        replay: &crate::providers::common::replay::Replay,
    ) -> Self {
        Self::with_transport(credentials, config, Arc::new(replay.clone()))
    }
}

/// Reads `{"models": [{"name": "models/…", "supportedGenerationMethods": […]}, …]}`: chat models
/// only. Gemini doesn't say which models call tools, so that stays unknown.
fn parse_models(value: &Value) -> Vec<ModelInfo> {
    let Some(models) = value["models"].as_array() else { return Vec::new() };
    models
        .iter()
        .filter_map(|model| {
            let name = model["name"].as_str()?;
            let id = name.strip_prefix("models/").unwrap_or(name).to_string();
            let methods =
                model["supportedGenerationMethods"].as_array().or_else(|| model["supported_actions"].as_array())?;
            methods.iter().any(|m| m.as_str() == Some("generateContent")).then_some(ModelInfo {
                id,
                supports_tools: None,
                free: None,
            })
        })
        .collect()
}

async fn error_response(response: Response, key: &str) -> BrainError {
    let Response { status, retry_after, body } = response;
    let bytes = read_body(body, MAX_ERROR_BODY).await;
    errors::from_status(status, retry_after.as_deref(), &bytes, key)
}
