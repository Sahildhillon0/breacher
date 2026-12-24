//! Tests for [`GeminiBrain`] against SSE fixtures written from the documented response shape. No
//! test here touches the network except `live_gemini_tool_loop`, which is `#[ignore]`d.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};

use breacher_contracts::conformance::brain::run;
use breacher_contracts::{
    AccountInfo, AccountRef, Action, ActionId, ActionRequest, Brain, BrainError, BrainEvent, Content, Context,
    Credential, Credentials, CredentialsError, Intent, Limits, Message, Primer, ProviderId, Revocation, Role,
    SandboxAction, SandboxActionKind, Secret, SessionId, Timestamp, Usage,
};

use super::request::NO_SIGNATURE;
use super::{GeminiBrain, GeminiConfig, PROVIDER};
use crate::providers::common::transport::{Method, Request, Response, Transport};

const KEY: &str = "AIzaSyTestKeyNeverShown0123456789";

struct Canned {
    status: u16,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Sent {
    method: Method,
    url: String,
    key: Option<String>,
    key_sensitive: bool,
    authorization: Option<String>,
    body: Option<Value>,
}

#[derive(Default)]
struct Fixtures {
    responses: Mutex<VecDeque<Canned>>,
    sent: Mutex<Vec<Sent>>,
}

impl Fixtures {
    fn with(responses: Vec<Canned>) -> Arc<Self> {
        Arc::new(Self { responses: Mutex::new(responses.into()), sent: Mutex::default() })
    }
    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl Transport for Fixtures {
    async fn send(&self, request: Request) -> Result<Response, String> {
        let key = request.headers.get("x-goog-api-key");
        self.sent.lock().unwrap().push(Sent {
            method: request.method,
            url: request.url.clone(),
            key: key.and_then(|v| v.to_str().ok()).map(str::to_string),
            key_sensitive: key.is_some_and(|v| v.is_sensitive()),
            authorization: request.headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string),
            body: request.body.as_deref().map(|b| serde_json::from_slice(b).unwrap()),
        });
        let canned = self.responses.lock().unwrap().pop_front().expect("a canned response");
        let chunks: Vec<Result<Bytes, String>> =
            canned.body.chunks(7).map(|chunk| Ok(Bytes::copy_from_slice(chunk))).collect();
        Ok(Response { status: canned.status, retry_after: None, body: futures::stream::iter(chunks).boxed() })
    }
}

fn fixture(name: &str) -> Canned {
    let path = format!("{}/src/providers/gemini/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    Canned { status: 200, body: std::fs::read(&path).unwrap_or_else(|_| panic!("fixture {path}")) }
}

fn http_error(status: u16, body: Value) -> Canned {
    Canned { status, body: serde_json::to_vec(&body).unwrap() }
}

/// One Gemini account with the credential given.
struct OneAccount(Credential);

#[async_trait]
impl Credentials for OneAccount {
    async fn list(&self, _provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        Ok(Vec::new())
    }
    async fn get(&self, account: &AccountRef) -> Result<Credential, CredentialsError> {
        if account == &gemini() || account == &vertex() {
            Ok(self.0.clone())
        } else {
            Err(CredentialsError::NotFound(account.clone()))
        }
    }
    async fn default_account(&self, _provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        Ok(Some(gemini()))
    }
    async fn add(&self, _account: AccountRef, _credential: Credential) -> Result<AccountInfo, CredentialsError> {
        Err(CredentialsError::Unsupported("test".into()))
    }
    async fn remove(&self, _account: &AccountRef) -> Result<Revocation, CredentialsError> {
        Ok(Revocation::NotApplicable)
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
        Err(CredentialsError::Unsupported("not needed by the brain".into()))
    }
}

fn gemini() -> AccountRef {
    AccountRef::new(PROVIDER, "default")
}

fn vertex() -> AccountRef {
    AccountRef::new("vertex", "default")
}

fn brain(fixtures: &Arc<Fixtures>) -> GeminiBrain {
    GeminiBrain::with_transport(
        Arc::new(OneAccount(Credential::ApiKey(Secret::new(KEY)))),
        GeminiConfig::new("gemini-3.8-flash"),
        fixtures.clone(),
    )
}

fn context(messages: Vec<Message>) -> Context {
    Context {
        session: SessionId::new("s1"),
        account: gemini(),
        model: None,
        instructions: "You are Breacher.".into(),
        primer: Primer::default(),
        messages,
        sandbox_actions: SandboxActionKind::ALL.to_vec(),
        knowledge_tools: vec![],
        planning: false,
        subagents: true,
        limits: Limits::default(),
    }
}

fn hello() -> Context {
    context(vec![Message::text(Role::User, "hello", Timestamp(0))])
}

async fn collect(brain: &GeminiBrain, context: Context) -> Vec<Result<BrainEvent, BrainError>> {
    brain.think(context).await.expect("think").collect().await
}

fn ok(items: Vec<Result<BrainEvent, BrainError>>) -> Vec<BrainEvent> {
    items.into_iter().map(|item| item.expect("no error")).collect()
}

fn intents(events: &[BrainEvent]) -> Vec<Intent> {
    events
        .iter()
        .filter_map(|e| match e {
            BrainEvent::Intent { intent } => Some(intent.clone()),
            _ => None,
        })
        .collect()
}

fn usage() -> BrainEvent {
    // 812 prompt; 21 answer + 140 thinking, at gemini-3.8-flash's $0.75 / $3.75 per MTok.
    BrainEvent::Usage {
        usage: Usage {
            input_tokens: 812,
            output_tokens: 161,
            cached_tokens: 0,
            cost_micro_usd: Some((812 * 750 + 161 * 3_750_u64).div_ceil(1000)),
        },
    }
}

#[tokio::test]
async fn text_streams_live_thoughts_stay_private_and_the_signature_is_kept() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    assert_eq!(
        events,
        vec![
            BrainEvent::TextDelta { text: "Hello".into() },
            BrainEvent::TextDelta { text: " there.".into() },
            BrainEvent::Reasoning {
                provider: ProviderId::new(PROVIDER),
                data: json!({ "text": true, "signature": "U0lHLVRFWFQ=" })
            },
            BrainEvent::Intent { intent: Intent::Say { text: "Hello there.".into() } },
            BrainEvent::Intent { intent: Intent::Done { summary: "done".into() } },
            usage(),
        ]
    );
    assert!(!format!("{events:?}").contains("Thinking about it"), "a thought summary is never shown");
}

#[tokio::test]
async fn the_request_uses_the_native_api_and_the_key_only_in_a_sensitive_header() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    collect(&brain(&fixtures), hello()).await;
    let sent = &fixtures.sent()[0];
    assert_eq!(sent.method, Method::Post);
    assert_eq!(
        sent.url,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.8-flash:streamGenerateContent?alt=sse"
    );
    assert!(!sent.url.contains(KEY) && !sent.url.contains("key="), "never in the URL");
    assert_eq!(sent.key.as_deref(), Some(KEY));
    assert!(sent.key_sensitive, "marked sensitive, so it never shows in debug output");
    let body = sent.body.as_ref().unwrap();
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "You are Breacher.");
    assert_eq!(body["contents"], json!([{ "role": "user", "parts": [{ "text": "hello" }] }]));
    let declarations = body["tools"][0]["functionDeclarations"].as_array().unwrap();
    assert!(declarations.iter().any(|d| d["name"] == "exec" && d["parametersJsonSchema"]["type"] == "object"));
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 16_384);
}

#[tokio::test]
async fn a_tool_call_comes_with_its_signature_first_and_text_before_it() {
    let fixtures = Fixtures::with(vec![fixture("tool_call.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    let signature = events.iter().position(|e| matches!(e, BrainEvent::Reasoning { .. })).unwrap();
    let act = events.iter().position(|e| matches!(e, BrainEvent::Intent { intent: Intent::Act { .. } })).unwrap();
    assert_eq!(
        events[signature],
        BrainEvent::Reasoning {
            provider: ProviderId::new(PROVIDER),
            data: json!({ "call": "8f2b1a3c", "signature": "U0lHLUNBTEw=" })
        }
    );
    assert!(signature < act, "recorded before the call it belongs to");
    assert_eq!(
        intents(&events),
        vec![
            Intent::Say { text: "Let me look.".into() },
            Intent::Act {
                request: ActionRequest {
                    id: ActionId::new("8f2b1a3c"),
                    action: Action::Sandbox { action: SandboxAction::ReadFile { path: "src/main.rs".into() } },
                    reason: None,
                }
            },
        ],
        "no Done after a call"
    );
}

#[tokio::test]
async fn parallel_calls_keep_their_order_and_only_the_first_is_signed() {
    let fixtures = Fixtures::with(vec![fixture("parallel.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    let signatures: Vec<&BrainEvent> = events.iter().filter(|e| matches!(e, BrainEvent::Reasoning { .. })).collect();
    assert_eq!(signatures.len(), 1);
    let ids: Vec<String> = intents(&events)
        .into_iter()
        .filter_map(|i| match i {
            Intent::Act { request } => Some(request.id.as_str().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["a1", "a2"]);
}

#[tokio::test]
async fn calls_without_ids_get_unique_ones() {
    let fixtures = Fixtures::with(vec![fixture("no_ids.sse"), fixture("no_ids.sse")]);
    let brain = brain(&fixtures);
    let mut ids = Vec::new();
    for _ in 0..2 {
        for intent in intents(&ok(collect(&brain, hello()).await)) {
            if let Intent::Act { request } = intent {
                ids.push(request.id.as_str().to_string());
            }
        }
    }
    assert_eq!(ids.len(), 4);
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), 4, "unique across answers too: {ids:?}");
}

#[tokio::test]
async fn the_signature_goes_back_on_its_call_in_the_next_request() {
    // A step as the controller records it, then its result: the next request carries both.
    let fixtures = Fixtures::with(vec![fixture("tool_call.sse"), fixture("text.sse")]);
    let brain = brain(&fixtures);
    let mut ctx = hello();
    for event in ok(collect(&brain, ctx.clone()).await) {
        match event {
            BrainEvent::Reasoning { provider, data } => ctx.messages.push(Message {
                role: Role::Agent,
                content: Content::Reasoning { provider, data },
                at: Timestamp(1),
            }),
            BrainEvent::Intent { intent: Intent::Say { text } } => {
                ctx.messages.push(Message::text(Role::Agent, text, Timestamp(1)))
            }
            BrainEvent::Intent { intent: Intent::Act { request } } => {
                let observation = breacher_contracts::Observation::new(
                    request.id.clone(),
                    breacher_contracts::Outcome::File { content: "fn main() {}".into(), hash: "h".into() },
                );
                ctx.messages.push(Message {
                    role: Role::Agent,
                    content: Content::Action { request },
                    at: Timestamp(1),
                });
                ctx.messages.push(Message {
                    role: Role::Observation,
                    content: Content::Observation { observation },
                    at: Timestamp(1),
                });
            }
            _ => {}
        }
    }
    collect(&brain, ctx).await;
    let body = fixtures.sent()[1].body.clone().unwrap();
    let model = &body["contents"][1];
    assert_eq!(model["role"], "model");
    assert_eq!(model["parts"][0], json!({ "text": "Let me look." }));
    assert_eq!(model["parts"][1]["functionCall"]["id"], "8f2b1a3c");
    assert_eq!(model["parts"][1]["thoughtSignature"], "U0lHLUNBTEw=", "exactly the part it came with");
    assert_eq!(body["contents"][2]["parts"][0]["functionResponse"]["id"], "8f2b1a3c");
    assert!(!body.to_string().contains(NO_SIGNATURE), "a real signature needs no placeholder");
}

#[tokio::test]
async fn the_output_limit_drops_cut_calls_and_says_why() {
    let fixtures = Fixtures::with(vec![fixture("max_tokens.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    assert_eq!(
        intents(&events),
        vec![
            Intent::Say { text: "A long answer that".into() },
            Intent::Done { summary: "stopped: output limit".into() }
        ]
    );
}

#[tokio::test]
async fn blocked_malformed_cut_and_failing_streams_are_errors_that_never_show_the_key() {
    for (name, expect) in [
        ("safety.sse", "Gemini blocked the answer (SAFETY)"),
        ("blocked_prompt.sse", "Gemini blocked the prompt (PROHIBITED_CONTENT)"),
        ("malformed_call.sse", "MALFORMED_FUNCTION_CALL"),
        ("malformed.sse", "not valid JSON"),
        ("truncated.sse", "ended before the answer finished"),
        ("stream_error.sse", "overloaded"),
    ] {
        let fixtures = Fixtures::with(vec![fixture(name)]);
        let items = collect(&brain(&fixtures), hello()).await;
        let err = items.iter().find_map(|i| i.as_ref().err()).unwrap_or_else(|| panic!("{name}: no error"));
        let text = err.to_string();
        assert!(text.contains(expect), "{name}: {text}");
        assert!(!text.contains(KEY), "{name}: the key leaked: {text}");
        assert!(items.last().unwrap().is_err(), "{name}: the error ends the stream");
    }
}

#[tokio::test]
async fn a_call_it_cant_run_goes_back_to_the_model_as_its_error_and_the_turn_goes_on() {
    for (name, tool, why) in [("unknown_tool.sse", "rm_rf", "isn't offered now")] {
        let fixtures = Fixtures::with(vec![fixture(name)]);
        let items = collect(&brain(&fixtures), hello()).await;
        assert!(items.iter().all(Result::is_ok), "{name}: no error ends the turn: {items:?}");
        let unavailable = items.iter().find_map(|i| match i {
            Ok(BrainEvent::Intent { intent: Intent::Act { request } }) => match &request.action {
                breacher_contracts::Action::Unavailable { tool, why, .. } => Some((tool.clone(), why.clone())),
                _ => None,
            },
            _ => None,
        });
        let (called, said) = unavailable.unwrap_or_else(|| panic!("{name}: {items:?}"));
        assert_eq!(called, tool, "{name}");
        assert!(said.contains(why), "{name}: {said}");
    }
}

#[tokio::test]
async fn http_errors_map_and_the_key_stays_out() {
    let bad_key = json!({ "error": { "code": 400, "message": format!("API key not valid. {KEY}"), "status": "INVALID_ARGUMENT",
        "details": [{ "reason": "API_KEY_INVALID" }] } });
    let fixtures = Fixtures::with(vec![http_error(400, bad_key)]);
    let Err(err) = brain(&fixtures).think(hello()).await else { panic!("an error") };
    assert!(matches!(&err, BrainError::Auth(_)), "{err:?}");
    assert!(!err.to_string().contains(KEY));
}

#[tokio::test]
async fn models_are_listed_across_pages_chat_models_only() {
    let fixtures = Fixtures::with(vec![fixture("models.json"), fixture("models_2.json")]);
    let brain = brain(&fixtures);
    let ids: Vec<String> = brain.list_models(&gemini()).await.unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["gemini-3.8-flash", "gemini-3.1-pro-preview"], "no embedding model, no `models/` prefix");
    let urls: Vec<String> = fixtures.sent().into_iter().map(|s| s.url).collect();
    assert_eq!(
        urls[1],
        "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000&pageToken=page%20two%2F%3D%3D"
    );
    assert!(urls.iter().all(|u| !u.contains(KEY)));
}

#[tokio::test]
async fn verify_lists_the_models_and_finds_the_configured_one() {
    let fixtures = Fixtures::with(vec![fixture("models_2.json")]);
    let err = brain(&fixtures).verify(&gemini()).await.unwrap_err();
    assert!(err.to_string().contains("doesn't offer the model `gemini-3.8-flash`"), "{err}");
    let fixtures = Fixtures::with(vec![fixture("models.json"), fixture("models_2.json")]);
    brain(&fixtures).verify(&gemini()).await.unwrap();
}

#[tokio::test]
async fn a_model_id_that_would_change_the_url_is_refused() {
    let fixtures = Fixtures::with(vec![]);
    let mut ctx = hello();
    ctx.model = Some("gemini-3.8-flash:generateContent?key=x#".into());
    assert!(brain(&fixtures).think(ctx).await.is_err());
    assert!(fixtures.sent().is_empty(), "nothing was sent");
}

#[tokio::test]
async fn only_api_keys_and_only_gemini_accounts() {
    let fixtures = Fixtures::with(vec![]);
    let token = GeminiBrain::with_transport(
        Arc::new(OneAccount(Credential::BearerToken { token: Secret::new(KEY), expires_at: None, refresh: None })),
        GeminiConfig::new("gemini-3.8-flash"),
        fixtures.clone(),
    );
    assert!(matches!(token.think(hello()).await, Err(BrainError::Auth(_))));
    let mut ctx = hello();
    ctx.account = AccountRef::new("anthropic", "default");
    assert!(matches!(brain(&fixtures).think(ctx).await, Err(BrainError::Auth(_))));
}

#[tokio::test]
async fn conforms_with_recorded_streams() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    run(&brain(&fixtures), gemini()).await;
}

/// Gemini, for real: the conformance suite, then a two-request tool loop that sends the call's
/// signature back. By hand only, with a key:
/// `GEMINI_API_KEY=… BREACHER_GEMINI_MODEL=gemini-3.8-flash cargo test -p breacher-brain -- --ignored live_gemini`
#[tokio::test]
#[ignore = "needs a Gemini API key and the network"]
async fn live_gemini_tool_loop() {
    let key = std::env::var("GEMINI_API_KEY").expect("GEMINI_API_KEY");
    let model = std::env::var("BREACHER_GEMINI_MODEL").unwrap_or_else(|_| "gemini-3.8-flash".into());
    let brain = GeminiBrain::new(Arc::new(OneAccount(Credential::ApiKey(Secret::new(key)))), GeminiConfig::new(model))
        .expect("client");
    brain.verify(&gemini()).await.expect("the key works and the model is offered");
    run(&brain, gemini()).await;
    let mut ctx = context(vec![Message::text(
        Role::User,
        "Use the exec tool to run `echo breacher-live-check`, then reply with only its output.",
        Timestamp(0),
    )]);
    for round in 0..2 {
        let mut acted = false;
        for event in ok(collect(&brain, ctx.clone()).await) {
            match event {
                BrainEvent::Reasoning { provider, data } => ctx.messages.push(Message {
                    role: Role::Agent,
                    content: Content::Reasoning { provider, data },
                    at: Timestamp(0),
                }),
                BrainEvent::Intent { intent: Intent::Say { text } } => {
                    ctx.messages.push(Message::text(Role::Agent, text, Timestamp(0)))
                }
                BrainEvent::Intent { intent: Intent::Act { request } } => {
                    acted = true;
                    let observation = breacher_contracts::Observation::new(
                        request.id.clone(),
                        breacher_contracts::Outcome::Exec {
                            exit_code: Some(0),
                            stdout: "breacher-live-check\n".into(),
                            stderr: String::new(),
                        },
                    );
                    ctx.messages.push(Message {
                        role: Role::Agent,
                        content: Content::Action { request },
                        at: Timestamp(0),
                    });
                    ctx.messages.push(Message {
                        role: Role::Observation,
                        content: Content::Observation { observation },
                        at: Timestamp(0),
                    });
                }
                _ => {}
            }
        }
        if round == 0 {
            assert!(acted, "the model called the tool");
        }
    }
    let last = ctx.messages.iter().rev().find_map(|m| match &m.content {
        Content::Text { text } if m.role == Role::Agent => Some(text.clone()),
        _ => None,
    });
    assert!(last.unwrap_or_default().contains("breacher-live-check"));
}

// ---------------------------------------------------------------------------------------------
// Through Vertex AI (D-115)
// ---------------------------------------------------------------------------------------------

const VERTEX_TOKEN: &str = "ya29.vertex-token-never-shown-3c8d";
const T: Timestamp = Timestamp(0);

fn on_vertex(fixtures: &Arc<Fixtures>) -> GeminiBrain {
    let session = breacher_contracts::CloudSession::Bearer { token: Secret::new(VERTEX_TOKEN), expires_at: None };
    GeminiBrain::with_transport(
        Arc::new(OneAccount(Credential::CloudSession(session))),
        GeminiConfig::vertex("my-project", "global", "gemini-3.8-flash"),
        fixtures.clone(),
    )
}

fn vertex_context(messages: Vec<Message>) -> Context {
    Context { account: vertex(), ..context(messages) }
}

#[tokio::test]
async fn vertex_takes_the_gcloud_token_on_v1beta1_and_its_reasoning_is_its_own() {
    let fixtures = Fixtures::with(vec![fixture("tool_call.sse")]);
    let events = ok(collect(&on_vertex(&fixtures), vertex_context(vec![Message::text(Role::User, "go", T)])).await);
    let sent = &fixtures.sent()[0];
    assert_eq!(
        sent.url,
        "https://aiplatform.googleapis.com/v1beta1/projects/my-project/locations/global/publishers/google/models/gemini-3.8-flash:streamGenerateContent?alt=sse"
    );
    assert_eq!(sent.authorization.as_deref(), Some(format!("Bearer {VERTEX_TOKEN}").as_str()));
    assert!(sent.key.is_none(), "no API key header");
    let reasoning: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            BrainEvent::Reasoning { provider, .. } => Some(provider.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, ["vertex"], "Vertex's signatures are tagged as Vertex's");
    assert!(events.iter().any(|e| matches!(e, BrainEvent::Usage { usage: Usage { cost_micro_usd: None, .. } })));
}

#[tokio::test]
async fn vertex_sends_back_only_its_own_signatures() {
    let request = |id: &str| ActionRequest {
        id: ActionId::new(id),
        action: Action::Sandbox { action: SandboxAction::ReadFile { path: "a.rs".into() } },
        reason: None,
    };
    let observation = |id: &str| {
        breacher_contracts::Observation::new(
            ActionId::new(id),
            breacher_contracts::Outcome::File { content: "x".into(), hash: "h".into() },
        )
    };
    let mut messages = vec![Message::text(Role::User, "go", T)];
    for (provider, id, signature) in [(PROVIDER, "c1", "SIG-AISTUDIO"), ("vertex", "c2", "SIG-VERTEX")] {
        messages.push(Message {
            role: Role::Agent,
            content: Content::Reasoning {
                provider: ProviderId::new(provider),
                data: json!({ "call": id, "signature": signature }),
            },
            at: T,
        });
        messages.push(Message { role: Role::Agent, content: Content::Action { request: request(id) }, at: T });
        messages.push(Message {
            role: Role::Observation,
            content: Content::Observation { observation: observation(id) },
            at: T,
        });
    }
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let _ = collect(&on_vertex(&fixtures), vertex_context(messages)).await;
    let body = fixtures.sent()[0].body.clone().unwrap().to_string();
    assert!(body.contains("SIG-VERTEX") && !body.contains("SIG-AISTUDIO"), "{body}");
    assert!(body.contains(NO_SIGNATURE), "the Gemini API's call gets the placeholder: {body}");
}

#[tokio::test]
async fn vertex_is_checked_with_one_token_and_has_no_model_list() {
    let fixtures = Fixtures::with(vec![Canned { status: 200, body: b"{}".to_vec() }]);
    on_vertex(&fixtures).verify(&vertex()).await.unwrap();
    let sent = &fixtures.sent()[0];
    assert!(sent.url.ends_with("/publishers/google/models/gemini-3.8-flash:generateContent"), "{}", sent.url);
    assert_eq!(sent.body.as_ref().unwrap()["generationConfig"]["maxOutputTokens"], 1);

    let denied = json!({ "error": { "code": 403, "status": "PERMISSION_DENIED", "message": "aiplatform.endpoints.predict denied" } });
    let fixtures = Fixtures::with(vec![http_error(403, denied)]);
    let err = on_vertex(&fixtures).verify(&vertex()).await.unwrap_err();
    assert!(matches!(&err, BrainError::Auth(why) if why.contains("predict denied")), "{err:?}");
    assert!(on_vertex(&Fixtures::with(vec![])).list_models(&vertex()).await.is_err());
}

#[test]
fn a_vertex_setting_that_could_change_the_url_is_refused() {
    let credentials: Arc<dyn Credentials> = Arc::new(OneAccount(Credential::ApiKey(Secret::new(KEY))));
    assert!(GeminiBrain::new(credentials.clone(), GeminiConfig::vertex("p/../x", "global", "m")).is_err());
    assert!(GeminiBrain::new(credentials, GeminiConfig::vertex("p", "evil.com#", "m")).is_err());
}
