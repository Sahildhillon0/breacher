//! Claude through a cloud (D-115): each route's URL, auth, body and stream framing, against
//! recorded events. Nothing here touches the network or runs a cloud tool.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};

use breacher_contracts::{
    AccountInfo, AccountRef, Brain, BrainError, BrainEvent, CloudSession, Context, Credential, Credentials,
    CredentialsError, Intent, Limits, Message, Primer, ProviderId, Role, SandboxActionKind, Secret, SessionId,
    Timestamp,
};

use super::{AnthropicBrain, AnthropicConfig};
use crate::providers::common::eventstream::frame;
use crate::providers::common::sse::SseParser;
use crate::providers::common::transport::{Request, Response, Transport};

const TOKEN: &str = "ya29.cloud-token-never-shown-5e1a";
const SESSION_TOKEN: &str = "aws-session-token-never-shown-77c3";

struct Sent {
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Sent {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct Fixtures {
    responses: Mutex<VecDeque<(u16, Vec<u8>)>>,
    sent: Mutex<Vec<Sent>>,
}

impl Fixtures {
    fn with(responses: Vec<(u16, Vec<u8>)>) -> Arc<Self> {
        Arc::new(Self { responses: Mutex::new(responses.into()), sent: Mutex::default() })
    }
}

#[async_trait]
impl Transport for Fixtures {
    async fn send(&self, request: Request) -> Result<Response, String> {
        let headers = request
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or_default().to_string()))
            .collect();
        let body = request.body.as_deref().map(|b| serde_json::from_slice(b).unwrap()).unwrap_or(Value::Null);
        self.sent.lock().unwrap().push(Sent { url: request.url, headers, body });
        let (status, body) = self.responses.lock().unwrap().pop_front().expect("a canned response");
        let chunks: Vec<Result<Bytes, String>> = body.chunks(11).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        Ok(Response { status, retry_after: None, body: futures::stream::iter(chunks).boxed() })
    }
}

/// Any account gets this credential.
struct Gives(Result<Credential, CredentialsError>);

#[async_trait]
impl Credentials for Gives {
    async fn list(&self, _provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        Ok(Vec::new())
    }
    async fn get(&self, _account: &AccountRef) -> Result<Credential, CredentialsError> {
        self.0.clone()
    }
    async fn default_account(&self, _provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        Ok(None)
    }
    async fn add(&self, _account: AccountRef, _credential: Credential) -> Result<AccountInfo, CredentialsError> {
        Err(CredentialsError::Unsupported("test".into()))
    }
    async fn remove(&self, _account: &AccountRef) -> Result<breacher_contracts::Revocation, CredentialsError> {
        Ok(breacher_contracts::Revocation::NotApplicable)
    }
    async fn rename(&self, _account: &AccountRef, _label: &str) -> Result<AccountInfo, CredentialsError> {
        Err(CredentialsError::Unsupported("test".into()))
    }
    async fn set_default(&self, _account: &AccountRef) -> Result<(), CredentialsError> {
        Ok(())
    }
    async fn validate(&self, _account: &AccountRef) -> Result<(), CredentialsError> {
        Ok(())
    }
    async fn fingerprints(&self) -> Result<breacher_contracts::SecretFingerprints, CredentialsError> {
        Err(CredentialsError::Unsupported("test".into()))
    }
}

fn aws() -> Credential {
    Credential::CloudSession(CloudSession::Aws {
        access_key_id: Secret::new("ASIATESTACCESSKEY"),
        secret_access_key: Secret::new("aws-secret-never-sent-0b9d"),
        session_token: Some(Secret::new(SESSION_TOKEN)),
        expires_at: None,
    })
}

fn bearer() -> Credential {
    Credential::CloudSession(CloudSession::Bearer { token: Secret::new(TOKEN), expires_at: None })
}

fn brain(config: AnthropicConfig, credential: Credential, fixtures: &Arc<Fixtures>) -> AnthropicBrain {
    AnthropicBrain::with_transport(Arc::new(Gives(Ok(credential))), config.checked().unwrap(), fixtures.clone())
}

fn context(provider: &str) -> Context {
    Context {
        session: SessionId::new("s"),
        account: AccountRef::new(provider, "work"),
        model: None,
        instructions: "You are Breacher.".into(),
        primer: Primer::default(),
        messages: vec![Message::text(Role::User, "read a.rs", Timestamp(0))],
        sandbox_actions: SandboxActionKind::ALL.to_vec(),
        knowledge_tools: vec![],
        planning: false,
        subagents: true,
        limits: Limits::default(),
    }
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/src/providers/anthropic/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// A recorded Claude API stream as Bedrock sends it: each event's JSON, base64, in a chunk.
fn as_bedrock(sse: &[u8]) -> Vec<u8> {
    let mut parser = SseParser::default();
    let events = parser.push(sse).unwrap();
    events
        .into_iter()
        .flat_map(|event| {
            let payload = json!({ "bytes": base64::engine::general_purpose::STANDARD.encode(event.data) });
            frame(
                &[(":message-type", "event"), (":event-type", "chunk"), (":content-type", "application/json")],
                payload.to_string().as_bytes(),
            )
        })
        .collect()
}

async fn run(brain: &AnthropicBrain, provider: &str) -> Vec<Result<BrainEvent, BrainError>> {
    brain.think(context(provider)).await.expect("think").collect().await
}

fn intents(events: &[Result<BrainEvent, BrainError>]) -> Vec<Intent> {
    events
        .iter()
        .filter_map(|e| match e {
            Ok(BrainEvent::Intent { intent }) => Some(intent.clone()),
            _ => None,
        })
        .collect()
}

fn cost(events: &[Result<BrainEvent, BrainError>]) -> Option<Option<u64>> {
    events.iter().find_map(|e| match e {
        Ok(BrainEvent::Usage { usage }) => Some(usage.cost_micro_usd),
        _ => None,
    })
}

#[tokio::test]
async fn bedrock_is_signed_with_the_accounts_keys_and_its_event_stream_reads_like_the_api() {
    let fixtures = Fixtures::with(vec![(200, as_bedrock(&fixture("tool_use.sse")))]);
    let config = AnthropicConfig::bedrock("us-east-1", "global.anthropic.claude-sonnet-5-5");
    let events = run(&brain(config, aws(), &fixtures), "bedrock").await;
    let said = intents(&events);
    assert!(said.iter().any(|i| matches!(i, Intent::Act { .. })), "the tool call came through: {said:?}");
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(cost(&events), Some(None), "Bedrock prices Claude its own way: no guessed price");

    let sent = &fixtures.sent.lock().unwrap()[0];
    assert_eq!(
        sent.url,
        "https://bedrock-runtime.us-east-1.amazonaws.com/model/global.anthropic.claude-sonnet-5-5/invoke-with-response-stream"
    );
    assert!(sent.body.get("model").is_none() && sent.body.get("stream").is_none(), "{}", sent.body);
    assert_eq!(sent.body["anthropic_version"], "bedrock-2023-05-31");
    assert!(sent.body.get("fallbacks").is_none() && sent.body.get("cache_control").is_none());
    assert!(sent.body["system"][0].get("cache_control").is_none());
    let auth = sent.header("authorization").unwrap();
    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=ASIATESTACCESSKEY/"), "{auth}");
    assert!(
        auth.contains(
            "/us-east-1/bedrock/aws4_request, SignedHeaders=accept;content-type;host;x-amz-date;x-amz-security-token,"
        ),
        "{auth}"
    );
    assert_eq!(sent.header("x-amz-security-token"), Some(SESSION_TOKEN));
    assert_eq!(sent.header("accept"), Some("application/vnd.amazon.eventstream"));
    assert!(sent.header("x-api-key").is_none());
    let everything = format!("{} {:?} {}", sent.url, sent.headers, sent.body);
    assert!(!everything.contains("aws-secret-never-sent"), "the secret key signs; it never travels");
}

#[tokio::test]
async fn an_arn_model_is_encoded_in_the_path() {
    let fixtures = Fixtures::with(vec![(200, as_bedrock(&fixture("text.sse")))]);
    let arn = "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-5-5";
    let _ = run(&brain(AnthropicConfig::bedrock("us-east-1", arn), aws(), &fixtures), "bedrock").await;
    let url = fixtures.sent.lock().unwrap()[0].url.clone();
    assert!(
        url.contains("/model/arn%3Aaws%3Abedrock%3Aus-east-1%3A123456789012%3Ainference-profile%2Fus.anthropic"),
        "{url}"
    );
}

#[tokio::test]
async fn a_bedrock_exception_or_a_damaged_frame_ends_the_stream_with_an_error() {
    // Cut short: the stream ends before the message does.
    let mut cut = as_bedrock(&fixture("text.sse"));
    cut.truncate(cut.len() / 2);
    let fixtures = Fixtures::with(vec![(200, cut)]);
    let events = run(&brain(AnthropicConfig::bedrock("us-east-1", "m"), aws(), &fixtures), "bedrock").await;
    assert!(matches!(events.last(), Some(Err(BrainError::Network(_)))), "{events:?}");
    // One byte changed: its checksum fails, and nothing of it is used.
    let mut damaged = as_bedrock(&fixture("text.sse"));
    damaged[40] ^= 0x20;
    let fixtures = Fixtures::with(vec![(200, damaged)]);
    let events = run(&brain(AnthropicConfig::bedrock("us-east-1", "m"), aws(), &fixtures), "bedrock").await;
    assert!(matches!(events.last(), Some(Err(BrainError::Provider(why))) if why.contains("checksum")), "{events:?}");
    assert!(intents(&events).is_empty(), "nothing from a damaged stream is used");

    let throttled = frame(
        &[(":message-type", "exception"), (":exception-type", "throttlingException")],
        br#"{"message":"Too many requests"}"#,
    );
    let fixtures = Fixtures::with(vec![(200, throttled)]);
    let events = run(&brain(AnthropicConfig::bedrock("us-east-1", "m"), aws(), &fixtures), "bedrock").await;
    assert!(matches!(events.last(), Some(Err(BrainError::RateLimited { .. }))), "{events:?}");

    let failed = frame(
        &[(":message-type", "exception"), (":exception-type", "modelStreamErrorException")],
        format!(r#"{{"message":"model failed near {SESSION_TOKEN}"}}"#).as_bytes(),
    );
    let fixtures = Fixtures::with(vec![(200, failed)]);
    let events = run(&brain(AnthropicConfig::bedrock("us-east-1", "m"), aws(), &fixtures), "bedrock").await;
    let Some(Err(BrainError::Provider(why))) = events.last() else { panic!("{events:?}") };
    assert!(why.contains("modelStreamErrorException") && !why.contains(SESSION_TOKEN), "{why}");
}

#[tokio::test]
async fn vertex_takes_the_version_in_the_body_and_the_gcloud_token() {
    let fixtures = Fixtures::with(vec![(200, fixture("text.sse"))]);
    let config = AnthropicConfig::vertex("my-project", "global", "claude-sonnet-5-5");
    let events = run(&brain(config, bearer(), &fixtures), "vertex").await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(cost(&events), Some(None));
    {
        let sent = &fixtures.sent.lock().unwrap()[0];
        assert_eq!(
            sent.url,
            "https://aiplatform.googleapis.com/v1/projects/my-project/locations/global/publishers/anthropic/models/claude-sonnet-5-5:streamRawPredict"
        );
        assert_eq!(
            (sent.body["anthropic_version"].as_str(), sent.body.get("model")),
            (Some("vertex-2023-10-16"), None)
        );
        assert_eq!(sent.body["stream"], true);
        assert_eq!(sent.header("authorization").map(str::to_string), Some(format!("Bearer {TOKEN}")));
    }

    // A dated model keeps its `@`; a regional location has its own host.
    let fixtures = Fixtures::with(vec![(200, fixture("text.sse"))]);
    let config = AnthropicConfig::vertex("p", "us-east5", "claude-haiku-4-5@20251001");
    let _ = run(&brain(config, bearer(), &fixtures), "vertex").await;
    let url = fixtures.sent.lock().unwrap()[0].url.clone();
    assert!(
        url.starts_with("https://us-east5-aiplatform.googleapis.com/") && url.contains("/claude-haiku-4-5@20251001:"),
        "{url}"
    );
}

#[tokio::test]
async fn foundry_names_the_deployment_and_sends_the_entra_token() {
    let fixtures = Fixtures::with(vec![(200, fixture("text.sse"))]);
    let config = AnthropicConfig::foundry("https://my-res.services.ai.azure.com/", "claude-team");
    let events = run(&brain(config, bearer(), &fixtures), "azure").await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    let sent = &fixtures.sent.lock().unwrap()[0];
    assert_eq!(sent.url, "https://my-res.services.ai.azure.com/anthropic/v1/messages");
    assert_eq!(sent.body["model"], "claude-team");
    assert_eq!(sent.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(sent.header("authorization").map(str::to_string), Some(format!("Bearer {TOKEN}")));
    assert!(sent.header("x-api-key").is_none());
}

#[tokio::test]
async fn a_cloud_error_is_read_in_its_own_shape_and_the_token_never_shows() {
    let google =
        json!({ "error": { "code": 403, "status": "PERMISSION_DENIED", "message": format!("denied for {TOKEN}") } });
    let fixtures = Fixtures::with(vec![(403, google.to_string().into_bytes())]);
    let brain = brain(AnthropicConfig::vertex("p", "global", "claude-sonnet-5-5"), bearer(), &fixtures);
    let Err(BrainError::Auth(why)) = brain.think(context("vertex")).await else { panic!() };
    assert!(why.contains("denied for ***") && !why.contains(TOKEN), "{why}");

    // The check before saving: one token, and what's wrong is said.
    let aws_error = json!({ "message": "The provided model identifier is invalid." });
    let fixtures = Fixtures::with(vec![(400, aws_error.to_string().into_bytes())]);
    let brain = super::AnthropicBrain::with_transport(
        Arc::new(Gives(Ok(aws()))),
        AnthropicConfig::bedrock("us-east-1", "nope").checked().unwrap(),
        fixtures.clone(),
    );
    let err = brain.verify(&AccountRef::new("bedrock", "work")).await.unwrap_err();
    assert!(err.to_string().contains("model identifier is invalid"), "{err}");
    assert_eq!(fixtures.sent.lock().unwrap()[0].body["max_tokens"], 1);
}

#[tokio::test]
async fn the_wrong_credential_or_none_is_said_and_nothing_is_sent() {
    let fixtures = Fixtures::with(vec![]);
    let key = Credential::ApiKey(Secret::new("sk-ant-not-a-cloud"));
    let brain = brain(AnthropicConfig::bedrock("us-east-1", "m"), key, &fixtures);
    assert!(matches!(brain.think(context("bedrock")).await, Err(BrainError::Auth(_))));
    let brain = brain_of(bearer(), AnthropicConfig::bedrock("us-east-1", "m"), &fixtures);
    assert!(matches!(brain.think(context("bedrock")).await, Err(BrainError::Auth(why)) if why.contains("AWS keys")));
    let failing = AnthropicBrain::with_transport(
        Arc::new(Gives(Err(CredentialsError::RefreshFailed {
            account: AccountRef::new("vertex", "work"),
            why: "run `gcloud auth login --configuration=prod`".into(),
        }))),
        AnthropicConfig::vertex("p", "global", "m").checked().unwrap(),
        fixtures.clone(),
    );
    let Err(BrainError::Auth(why)) = failing.think(context("vertex")).await else { panic!() };
    assert!(why.contains("vertex:work") && why.contains("gcloud auth login"), "{why}");
    assert!(fixtures.sent.lock().unwrap().is_empty());
}

fn brain_of(credential: Credential, config: AnthropicConfig, fixtures: &Arc<Fixtures>) -> AnthropicBrain {
    brain(config, credential, fixtures)
}

#[test]
fn a_route_setting_that_could_change_the_url_is_refused() {
    assert!(AnthropicConfig::bedrock("us-east-1.evil.com#", "m").checked().is_err());
    assert!(AnthropicConfig::vertex("p/../x", "global", "m").checked().is_err());
    assert!(AnthropicConfig::foundry("https://evil.com", "d").checked().is_err());
    assert!(AnthropicConfig::foundry("http://res.services.ai.azure.com", "d").checked().is_err());
}
