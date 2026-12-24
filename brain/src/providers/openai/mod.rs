//! [`OpenAiBrain`]: OpenAI's models through the Responses API, with streaming, tool calls and
//! reasoning items carried between steps (D-100).
//!
//! Why Responses and not Chat Completions: from GPT-5.4 on, Chat Completions doesn't do tool
//! calling with any reasoning effort but `none`, and GPT-6 models need Responses for tools at all;
//! and only Responses can hand the model its reasoning back with the tool outputs, as the
//! function-calling guide requires. Requests use `store: false`, so nothing is kept at OpenAI
//! between steps; the reasoning comes back encrypted and goes back as it came. References:
//! developers.openai.com/api/docs/guides/function-calling, /guides/reasoning,
//! /guides/migrate-to-responses (read 2026-12-02).

mod pricing;
mod request;
mod stream;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use breacher_contracts::{
    AccountRef, Brain, BrainError, BrainEvent, BrainInfo, BrainStream, Context, Credential, Credentials,
    CredentialsError, ProviderId,
};

use self::stream::{Decoder, Items};
use crate::providers::common::cloud::{self, check_azure_endpoint};
use crate::providers::common::sse::{Decode, SseEvent, decode, read_body};
use crate::providers::common::transport::{Http, Method, Request, Response, Transport, header};
use crate::providers::common::{history, scrub, tools, trim};
use crate::providers::openai_compat::{ModelInfo, errors};

/// The provider id of OpenAI accounts, and of the reasoning items OpenAI sends back.
pub const PROVIDER: &str = "openai";
/// The provider id of OpenAI models through Azure / Microsoft Foundry (D-115), whose reasoning
/// is its own.
pub const AZURE: &str = "azure";
/// The OpenAI API.
pub const OPENAI_URL: &str = "https://api.openai.com/v1";
/// The most of an error response body that is read.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Settings for [`OpenAiBrain`]. The harness fills them from its config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiConfig {
    /// The model id (`gpt-5.4`); a context's `model` overrides it.
    pub model: String,
    /// API base URL, ending in `/v1`.
    pub base_url: String,
    /// Output token cap per step (reasoning included), unless the context sets one.
    pub max_output_tokens: u32,
    /// The model's context window in tokens; trimming keeps requests well inside it.
    pub context_window: u64,
    /// Through an Azure resource (its endpoint) with the account's Entra ID token (D-115), or
    /// `None` for the OpenAI API with a key.
    pub azure: Option<String>,
}

impl OpenAiConfig {
    /// The OpenAI API with `model`: a 272k window (the standard price tier), 32k output.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            base_url: OPENAI_URL.into(),
            max_output_tokens: 32_768,
            context_window: 272_000,
            azure: None,
        }
    }

    /// An OpenAI model deployed in an Azure resource (`https://<resource>.openai.azure.com` or
    /// `…services.ai.azure.com`), through its `/openai/v1` Responses API: `deployment` is the
    /// deployment's name.
    pub fn azure(endpoint: impl Into<String>, deployment: impl Into<String>) -> Self {
        let endpoint = endpoint.into().trim().trim_end_matches('/').to_string();
        Self { base_url: format!("{endpoint}/openai/v1"), azure: Some(endpoint), ..Self::new(deployment) }
    }
}

impl OpenAiBrain {
    /// Whose reasoning this brain makes and sends back.
    fn own(&self) -> &'static str {
        if self.config.azure.is_some() { AZURE } else { PROVIDER }
    }
}

/// OpenAI through the Responses API. Fetches the account's key on every request.
pub struct OpenAiBrain {
    credentials: Arc<dyn Credentials>,
    config: OpenAiConfig,
    transport: Arc<dyn Transport>,
    /// Reasoning items this account can't read (another organisation's), by id: left out of every
    /// later request.
    unreadable: Mutex<HashSet<String>>,
}

impl fmt::Debug for OpenAiBrain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiBrain").field("config", &self.config).finish_non_exhaustive()
    }
}

impl OpenAiBrain {
    /// A brain that talks to the network.
    pub fn new(credentials: Arc<dyn Credentials>, config: OpenAiConfig) -> Result<Self, BrainError> {
        if let Some(endpoint) = &config.azure {
            check_azure_endpoint(endpoint)?;
        }
        let transport = Http::new().map_err(BrainError::Other)?;
        Ok(Self::with_transport(credentials, config, Arc::new(transport)))
    }

    fn with_transport(credentials: Arc<dyn Credentials>, config: OpenAiConfig, transport: Arc<dyn Transport>) -> Self {
        let config = OpenAiConfig { base_url: config.base_url.trim_end_matches('/').to_string(), ..config };
        Self { credentials, config, transport, unreadable: Mutex::default() }
    }

    /// The chat models the key can use, from `GET /models` (which generates nothing, so it is also
    /// the free check of a key). OpenAI doesn't say which models are for chat, so embedding,
    /// audio, image, moderation and other special models are left out by name.
    pub async fn list_models(&self, account: &AccountRef) -> Result<Vec<ModelInfo>, BrainError> {
        if self.config.azure.is_some() {
            return Err(BrainError::Provider(
                "Azure lists deployments only through its management API: type the deployment's name".into(),
            ));
        }
        let key = self.key(account).await?;
        let response = self.send(&key, Method::Get, "models", None).await?;
        if response.status != 200 {
            return Err(error_response(response, &key).await);
        }
        let body = read_body(response.body, 8 * 1024 * 1024).await;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| BrainError::Provider("OpenAI's model list is not valid JSON".into()))?;
        Ok(parse_models(&value))
    }

    /// A live check. OpenAI's is free: the key works, and the configured model is offered. On
    /// Azure, where deployments can't be listed with an Entra ID token, it is a short request
    /// (16 tokens, the least the Responses API takes): the token, the resource and the
    /// deployment are all checked.
    pub async fn verify(&self, account: &AccountRef) -> Result<(), BrainError> {
        if self.config.azure.is_some() {
            let token = self.key(account).await?;
            let body =
                json!({ "model": self.config.model, "input": "Say OK.", "max_output_tokens": 16, "store": false });
            let body = serde_json::to_vec(&body).map_err(|err| BrainError::Other(err.to_string()))?;
            let response = self.send(&token, Method::Post, "responses", Some(body)).await?;
            if response.status == 200 {
                return Ok(());
            }
            return Err(error_response(response, &token).await);
        }
        let models = self.list_models(account).await?;
        if models.iter().any(|m| m.id == self.config.model) {
            return Ok(());
        }
        if !reasons(&self.config.model) {
            return Err(BrainError::Provider(format!(
                "`{}` isn't a reasoning model with tools, which Breacher needs from OpenAI: pick a newer one",
                self.config.model
            )));
        }
        let available: Vec<&str> = models.iter().map(|m| m.id.as_str()).take(10).collect();
        Err(BrainError::Provider(format!(
            "OpenAI doesn't offer the model `{}` to this key; it offers: {}",
            self.config.model,
            if available.is_empty() { "none".to_string() } else { available.join(", ") }
        )))
    }

    /// The bearer token: the OpenAI API's key, or the Azure account's Entra ID token.
    async fn key(&self, account: &AccountRef) -> Result<String, BrainError> {
        if self.config.azure.is_some() {
            return cloud::bearer(&cloud::session(&*self.credentials, account).await?);
        }
        if account.provider.as_str() != PROVIDER {
            return Err(BrainError::Auth(format!("`{account}` is not an OpenAI account")));
        }
        match self.credentials.get(account).await {
            Ok(Credential::ApiKey(key)) => Ok(key.expose().to_string()),
            Ok(other) => {
                Err(BrainError::Auth(format!("`{account}` uses {:?}; OpenAI takes an API key", other.method())))
            }
            Err(
                err @ (CredentialsError::NotFound(_) | CredentialsError::Expired(_) | CredentialsError::Invalid(_)),
            ) => Err(BrainError::Auth(err.to_string())),
            Err(err) => Err(BrainError::Other(err.to_string())),
        }
    }

    async fn send(&self, key: &str, method: Method, path: &str, body: Option<Vec<u8>>) -> Result<Response, BrainError> {
        let mut headers = HeaderMap::new();
        header(&mut headers, "authorization", &format!("Bearer {key}"), true).map_err(BrainError::Auth)?;
        if body.is_some() {
            header(&mut headers, "content-type", "application/json", false).map_err(BrainError::Other)?;
        }
        let url = format!("{}/{path}", self.config.base_url);
        self.transport.send(Request { method, url, headers, body }).await.map_err(|err| {
            let service = if self.config.azure.is_some() { "Azure" } else { "OpenAI" };
            BrainError::Network(format!("couldn't reach {service}: {}", scrub(&err, key)))
        })
    }

    /// The request body for a context.
    fn body(&self, context: &Context, model: &str) -> Result<(Value, tools::ToolMap), BrainError> {
        let (definitions, map) = tools::build(context);
        let tools_value: Vec<Value> = definitions.iter().map(request::function_tool).collect();
        let system = history::system(&context.instructions, &context.primer);
        let max_tokens = context.limits.max_output_tokens.unwrap_or(self.config.max_output_tokens);
        let fixed = trim::estimate(&json!(system)) + trim::estimate(&Value::Array(tools_value.clone()));
        let budget = self
            .config
            .context_window
            .saturating_sub(u64::from(max_tokens))
            .saturating_sub(self.config.context_window / 10)
            .saturating_sub(fixed);
        let fitted = trim::fit(&context.messages, Some(self.own()), budget, self.config.context_window)?;
        let mut input = request::input(&fitted.messages, fitted.trimmed, self.own());
        {
            let unreadable = self.unreadable.lock().unwrap_or_else(PoisonError::into_inner);
            input.retain(|item| reasoning_id(item).is_none_or(|id| !unreadable.contains(id)));
        }
        let mut body = json!({
            "model": model,
            "instructions": system,
            "input": input,
            "stream": true,
            // Nothing is kept at OpenAI; the reasoning comes back encrypted instead.
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "max_output_tokens": max_tokens,
        });
        if !tools_value.is_empty() {
            body["tools"] = Value::Array(tools_value);
        }
        Ok((body, map))
    }

    /// Takes the reasoning out of `body`, and remembers it for later requests; the reasoning this
    /// account makes from now on is still sent back. False when there was none.
    fn leave_reasoning_out(&self, body: &mut Value) -> bool {
        let Some(input) = body["input"].as_array_mut() else { return false };
        let before = input.len();
        let mut unreadable = self.unreadable.lock().unwrap_or_else(PoisonError::into_inner);
        input.retain(|item| {
            unreadable.extend(reasoning_id(item).map(str::to_string));
            item["type"] != "reasoning"
        });
        input.len() < before
    }
}

#[async_trait]
impl Brain for OpenAiBrain {
    fn describe(&self) -> BrainInfo {
        BrainInfo {
            provider: ProviderId::new(self.own()),
            model: self.config.model.clone(),
            context_window: Some(self.config.context_window),
        }
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        let model = context.model.clone().unwrap_or_else(|| self.config.model.clone());
        let key = self.key(&context.account).await?;
        let (mut body, map) = self.body(&context, &model)?;
        let encode = |body: &Value| {
            serde_json::to_vec(body).map_err(|err| BrainError::Other(format!("could not encode the request: {err}")))
        };
        let mut response = self.send(&key, Method::Post, "responses", Some(encode(&body)?)).await?;
        if response.status == 400 {
            let retry_after = response.retry_after.take();
            let said = read_body(response.body, MAX_ERROR_BODY).await;
            // Reasoning made on another organisation's account (the session was switched, D-104)
            // can't be decrypted on this one: once more without it, or the session is stuck.
            if !is_unreadable_reasoning(&said) || !self.leave_reasoning_out(&mut body) {
                return Err(errors::from_status(400, retry_after.as_deref(), &said, &key));
            }
            response = self.send(&key, Method::Post, "responses", Some(encode(&body)?)).await?;
        }
        if response.status != 200 {
            return Err(error_response(response, &key).await);
        }
        let decoder = Decoder::new(map, key, model);
        Ok(decode(response.body, if self.config.azure.is_some() { decoder.azure() } else { decoder }))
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
impl OpenAiBrain {
    /// A brain that answers from `replay` instead of the network.
    pub fn replaying(
        credentials: Arc<dyn Credentials>,
        config: OpenAiConfig,
        replay: &crate::providers::common::replay::Replay,
    ) -> Self {
        Self::with_transport(credentials, config, Arc::new(replay.clone()))
    }
}

/// Words in the ids of models that aren't for chat.
const NOT_CHAT: &[&str] = &[
    "embedding",
    "audio",
    "realtime",
    "tts",
    "transcribe",
    "whisper",
    "dall-e",
    "image",
    "moderation",
    "search",
    "davinci",
    "babbage",
    "sora",
];

/// Whether OpenAI's model `id` reasons and calls tools. The others refuse every request of
/// Breacher's, which asks for encrypted reasoning. Only for OpenAI's own ids: an Azure deployment's
/// name says nothing about its model.
fn reasons(id: &str) -> bool {
    let not = ["gpt-3", "gpt-4", "o1-mini", "o1-preview"];
    !not.iter().any(|prefix| id.starts_with(prefix)) && !id.contains("-chat")
}

/// A reasoning item's id.
fn reasoning_id(item: &Value) -> Option<&str> {
    if item["type"] == "reasoning" { item["id"].as_str() } else { None }
}

/// Whether a 400's body says the reasoning sent back can't be decrypted.
fn is_unreadable_reasoning(body: &[u8]) -> bool {
    let error = serde_json::from_slice::<Value>(body).map(|v| v["error"].clone()).unwrap_or(Value::Null);
    let message = error["message"].as_str().unwrap_or_default().to_lowercase();
    error["code"] == "invalid_encrypted_content"
        || (message.contains("encrypted content") && message.contains("could not be"))
}

fn parse_models(value: &Value) -> Vec<ModelInfo> {
    let Some(data) = value["data"].as_array() else { return Vec::new() };
    let mut models: Vec<ModelInfo> = data
        .iter()
        .filter_map(|model| model["id"].as_str())
        .filter(|id| {
            let chat =
                id.starts_with("gpt-") || (id.starts_with('o') && id[1..].starts_with(|c: char| c.is_ascii_digit()));
            chat && reasons(id) && !NOT_CHAT.iter().any(|word| id.contains(word))
        })
        .map(|id| ModelInfo { id: id.to_string(), supports_tools: None, free: None })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

async fn error_response(response: Response, key: &str) -> BrainError {
    let Response { status, retry_after, body } = response;
    let bytes = read_body(body, MAX_ERROR_BODY).await;
    errors::from_status(status, retry_after.as_deref(), &bytes, key)
}
