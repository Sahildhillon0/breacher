//! Tests for [`OpenAiBrain`] against Responses API fixtures written from the documented events. No
//! test here touches the network except `live_openai_tool_loop`, which is `#[ignore]`d.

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

use super::{OpenAiBrain, OpenAiConfig, PROVIDER};
use crate::providers::common::transport::{Method, Request, Response, Transport};

const KEY: &str = "sk-proj-test-key-never-shown-1234";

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
        let key = request.headers.get("authorization");
        self.sent.lock().unwrap().push(Sent {
            method: request.method,
            url: request.url.clone(),
            key: key.and_then(|v| v.to_str().ok()).map(str::to_string),
            key_sensitive: key.is_some_and(|v| v.is_sensitive()),
            body: request.body.as_deref().map(|b| serde_json::from_slice(b).unwrap()),
        });
        let canned = self.responses.lock().unwrap().pop_front().expect("a canned response");
        let chunks: Vec<Result<Bytes, String>> =
            canned.body.chunks(7).map(|chunk| Ok(Bytes::copy_from_slice(chunk))).collect();
        Ok(Response { status: canned.status, retry_after: None, body: futures::stream::iter(chunks).boxed() })
    }
}

fn fixture(name: &str) -> Canned {
    let path = format!("{}/src/providers/openai/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    Canned { status: 200, body: std::fs::read(&path).unwrap_or_else(|_| panic!("fixture {path}")) }
}

fn http_error(status: u16, body: Value) -> Canned {
    Canned { status, body: serde_json::to_vec(&body).unwrap() }
}

/// One OpenAI account with the credential given.
struct OneAccount(Credential);

#[async_trait]
impl Credentials for OneAccount {
    async fn list(&self, _provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        Ok(Vec::new())
    }
    async fn get(&self, account: &AccountRef) -> Result<Credential, CredentialsError> {
        if account == &openai() || account == &azure() {
            Ok(self.0.clone())
        } else {
            Err(CredentialsError::NotFound(account.clone()))
        }
    }
    async fn default_account(&self, _provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        Ok(Some(openai()))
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

fn azure() -> AccountRef {
    AccountRef::new("azure", "default")
}

fn openai() -> AccountRef {
    AccountRef::new(PROVIDER, "default")
}

fn brain(fixtures: &Arc<Fixtures>) -> OpenAiBrain {
    OpenAiBrain::with_transport(
        Arc::new(OneAccount(Credential::ApiKey(Secret::new(KEY)))),
        OpenAiConfig::new("gpt-5.4"),
        fixtures.clone(),
    )
}

fn context(messages: Vec<Message>) -> Context {
    Context {
        session: SessionId::new("s1"),
        account: openai(),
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

async fn collect(brain: &OpenAiBrain, context: Context) -> Vec<Result<BrainEvent, BrainError>> {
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

fn reasoning_item() -> Value {
    json!({ "type": "reasoning", "id": "rs_01", "summary": [], "encrypted_content": "gAAAAAB-enc", "status": "completed" })
}

fn usage() -> BrainEvent {
    // 1,200 in (1,000 cached), 300 out, at gpt-5.4's $2.50 / $0.25 / $15 per MTok.
    BrainEvent::Usage {
        usage: Usage {
            input_tokens: 1_200,
            output_tokens: 300,
            cached_tokens: 1_000,
            cost_micro_usd: Some((200 * 2_500 + 1_000 * 250 + 300 * 15_000_u64).div_ceil(1000)),
        },
    }
}

#[tokio::test]
async fn text_streams_live_and_the_reasoning_item_is_kept() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    assert_eq!(
        events,
        vec![
            BrainEvent::TextDelta { text: "Hello".into() },
            BrainEvent::TextDelta { text: " there.".into() },
            BrainEvent::Reasoning { provider: ProviderId::new(PROVIDER), data: reasoning_item() },
            BrainEvent::Intent { intent: Intent::Say { text: "Hello there.".into() } },
            BrainEvent::Intent { intent: Intent::Done { summary: "done".into() } },
            usage(),
        ]
    );
}

#[tokio::test]
async fn the_request_uses_responses_without_storing_and_the_key_only_in_a_sensitive_header() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    collect(&brain(&fixtures), hello()).await;
    let sent = &fixtures.sent()[0];
    assert_eq!(sent.method, Method::Post);
    assert_eq!(sent.url, "https://api.openai.com/v1/responses");
    assert_eq!(sent.key.as_deref(), Some(format!("Bearer {KEY}").as_str()));
    assert!(sent.key_sensitive);
    let body = sent.body.as_ref().unwrap();
    assert_eq!(body["store"], false);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["instructions"], "You are Breacher.");
    assert_eq!(body["input"], json!([{ "role": "user", "content": "hello" }]));
    assert_eq!(body["max_output_tokens"], 32_768);
    assert!(body["tools"].as_array().unwrap().iter().any(|t| t["name"] == "exec" && t["type"] == "function"));
}

#[tokio::test]
async fn a_tool_call_comes_after_its_reasoning_and_both_go_back_next_time() {
    let fixtures = Fixtures::with(vec![fixture("tool_call.sse"), fixture("text.sse")]);
    let brain = brain(&fixtures);
    let mut ctx = hello();
    let events = ok(collect(&brain, ctx.clone()).await);
    assert_eq!(
        intents(&events),
        vec![Intent::Act {
            request: ActionRequest {
                id: ActionId::new("call_abc"),
                action: Action::Sandbox { action: SandboxAction::ReadFile { path: "src/main.rs".into() } },
                reason: None,
            }
        }]
    );
    for event in events {
        match event {
            BrainEvent::Reasoning { provider, data } => ctx.messages.push(Message {
                role: Role::Agent,
                content: Content::Reasoning { provider, data },
                at: Timestamp(1),
            }),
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
    let input = fixtures.sent()[1].body.clone().unwrap()["input"].clone();
    assert_eq!(input[1]["type"], "reasoning");
    assert_eq!(input[1]["encrypted_content"], "gAAAAAB-enc", "the reasoning goes back as it came");
    assert!(input[1].get("status").is_none());
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "call_abc");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "call_abc");
}

#[tokio::test]
async fn parallel_calls_keep_their_order() {
    let fixtures = Fixtures::with(vec![fixture("parallel.sse")]);
    let ids: Vec<String> = intents(&ok(collect(&brain(&fixtures), hello()).await))
        .into_iter()
        .filter_map(|i| match i {
            Intent::Act { request } => Some(request.id.as_str().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["c1", "c2"]);
}

#[tokio::test]
async fn items_keep_the_order_they_came_in_and_two_messages_stay_apart() {
    let fixtures = Fixtures::with(vec![fixture("interleaved.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    let order: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            BrainEvent::Reasoning { data, .. } => data["id"].as_str().map(str::to_string),
            BrainEvent::Intent { intent: Intent::Say { text } } => Some(text.clone()),
            BrainEvent::Intent { intent: Intent::Act { request } } => Some(request.id.as_str().to_string()),
            BrainEvent::Intent { intent } => Some(format!("{intent:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["rs_1", "I'll check the config.", "rs_2", "c1", "Then the tests."]);
    let live: String = events
        .iter()
        .filter_map(|e| match e {
            BrainEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(live, "I'll check the config.\n\nThen the tests.");
}

#[tokio::test]
async fn a_refusal_is_said() {
    let fixtures = Fixtures::with(vec![fixture("refusal.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    assert!(events.contains(&BrainEvent::TextDelta { text: "I can't help".into() }), "{events:?}");
    assert_eq!(
        intents(&events),
        vec![Intent::Say { text: "I can't help with that.".into() }, Intent::Done { summary: "done".into() }]
    );
}

/// The session was switched from another organisation's account, whose reasoning this one can't
/// decrypt.
#[tokio::test]
async fn reasoning_the_account_cant_read_is_left_out_and_the_step_goes_on() {
    let refused = json!({ "error": {
        "code": "invalid_encrypted_content",
        "message": "The encrypted content for item rs_other could not be verified.",
    }});
    let fixtures = Fixtures::with(vec![http_error(400, refused.clone()), fixture("text.sse"), fixture("text.sse")]);
    let brain = brain(&fixtures);
    let kept = |id: &str| Message {
        role: Role::Agent,
        content: Content::Reasoning {
            provider: ProviderId::new(PROVIDER),
            data: json!({ "type": "reasoning", "id": id, "summary": [], "encrypted_content": "ENC" }),
        },
        at: Timestamp(1),
    };
    let said = |role, text: &str| Message::text(role, text, Timestamp(1));
    let mut ctx = hello();
    ctx.messages.extend([kept("rs_other"), said(Role::Agent, "hi"), said(Role::User, "again")]);
    let events = ok(collect(&brain, ctx.clone()).await);
    assert!(intents(&events).contains(&Intent::Say { text: "Hello there.".into() }));

    // The next step leaves it out from the start, and sends this account's own.
    ctx.messages.extend([kept("rs_own"), said(Role::Agent, "Hello there."), said(Role::User, "more")]);
    ok(collect(&brain, ctx).await);
    let sent: Vec<Vec<String>> = fixtures
        .sent()
        .iter()
        .map(|sent| {
            let input = sent.body.as_ref().unwrap()["input"].as_array().unwrap().clone();
            input.iter().filter(|i| i["type"] == "reasoning").map(|i| i["id"].as_str().unwrap().to_string()).collect()
        })
        .collect();
    assert_eq!(sent, [vec!["rs_other"], vec![], vec!["rs_own"]]);

    // With no reasoning to leave out, it is an error like any other, not a second request.
    let fixtures = Fixtures::with(vec![http_error(400, refused)]);
    let Err(err) = self::brain(&fixtures).think(hello()).await else { panic!("an error") };
    assert!(err.to_string().contains("could not be verified"), "{err}");
    assert_eq!(fixtures.sent().len(), 1);
}

#[tokio::test]
async fn the_output_limit_drops_cut_calls_and_says_why() {
    let fixtures = Fixtures::with(vec![fixture("incomplete.sse")]);
    let events = ok(collect(&brain(&fixtures), hello()).await);
    assert_eq!(
        intents(&events),
        vec![Intent::Say { text: "A long".into() }, Intent::Done { summary: "stopped: output limit".into() }]
    );
    // Its reasoning isn't kept: with the call cut, nothing would follow it, and the API
    // rejects a reasoning item without its following item, in every later request.
    assert!(
        !events.iter().any(|e| matches!(e, BrainEvent::Reasoning { .. })),
        "a cut step's reasoning is dropped: {events:?}"
    );
}

#[tokio::test]
async fn filtered_failed_malformed_and_cut_answers_are_errors_that_never_show_the_key() {
    for (name, expect) in [
        ("content_filter.sse", "filtered"),
        ("failed.sse", "The server had an error"),
        ("error.sse", "Rate limit reached"),
        ("malformed.sse", "not valid JSON"),
        ("truncated.sse", "ended before the answer finished"),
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
    for (name, tool, why) in
        [("unknown_tool.sse", "rm_rf", "isn't offered now"), ("bad_arguments.sse", "exec", "weren't valid JSON")]
    {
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
    let body = json!({ "error": { "message": format!("Incorrect API key provided: {KEY}"), "type": "invalid_request_error", "code": "invalid_api_key" } });
    let fixtures = Fixtures::with(vec![http_error(401, body)]);
    let Err(err) = brain(&fixtures).think(hello()).await else { panic!("an error") };
    assert!(matches!(&err, BrainError::Auth(_)), "{err:?}");
    assert!(!err.to_string().contains(KEY));
}

#[tokio::test]
async fn models_are_listed_chat_models_only() {
    let fixtures = Fixtures::with(vec![fixture("models.json")]);
    let ids: Vec<String> = brain(&fixtures).list_models(&openai()).await.unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["gpt-5.4", "gpt-5.4-mini", "gpt-6.2-sol", "o4-mini"]);
    let fixtures = Fixtures::with(vec![fixture("models.json")]);
    brain(&fixtures).verify(&openai()).await.unwrap();
}

/// Every request asks for encrypted reasoning, which these refuse.
#[tokio::test]
async fn models_that_dont_reason_arent_offered_and_the_check_says_why() {
    let ids =
        ["gpt-3.5-turbo-instruct", "gpt-4.1", "gpt-4o", "gpt-4o-2024-08-06", "gpt-5-chat-latest", "gpt-5.4", "o1-mini"];
    let list = || {
        let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id, "object": "model" })).collect();
        Canned { status: 200, body: serde_json::to_vec(&json!({ "data": data })).unwrap() }
    };
    let fixtures = Fixtures::with(vec![list(), list()]);
    let offered: Vec<String> =
        brain(&fixtures).list_models(&openai()).await.unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(offered, ["gpt-5.4"]);
    let old = OpenAiBrain::with_transport(
        Arc::new(OneAccount(Credential::ApiKey(Secret::new(KEY)))),
        OpenAiConfig::new("gpt-4o"),
        fixtures.clone(),
    );
    let err = old.verify(&openai()).await.unwrap_err().to_string();
    assert!(err.contains("`gpt-4o` isn't a reasoning model"), "{err}");
}

#[tokio::test]
async fn only_api_keys_and_only_openai_accounts() {
    let fixtures = Fixtures::with(vec![]);
    let mut ctx = hello();
    ctx.account = AccountRef::new("gemini", "default");
    assert!(matches!(brain(&fixtures).think(ctx).await, Err(BrainError::Auth(_))));
    assert!(fixtures.sent().is_empty());
}

#[tokio::test]
async fn conforms_with_recorded_streams() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    run(&brain(&fixtures), openai()).await;
}

/// OpenAI, for real: the conformance suite and one tool call. By hand only, with a key:
/// `OPENAI_API_KEY=… BREACHER_OPENAI_MODEL=gpt-5.4-mini cargo test -p breacher-brain -- --ignored live_openai`
#[tokio::test]
#[ignore = "needs an OpenAI API key and the network"]
async fn live_openai_tool_loop() {
    let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
    let model = std::env::var("BREACHER_OPENAI_MODEL").unwrap_or_else(|_| "gpt-5.4-mini".into());
    let brain = OpenAiBrain::new(Arc::new(OneAccount(Credential::ApiKey(Secret::new(key)))), OpenAiConfig::new(model))
        .expect("client");
    brain.verify(&openai()).await.expect("the key works and the model is offered");
    run(&brain, openai()).await;
    let ctx = context(vec![Message::text(Role::User, "Use the exec tool to run `echo hi`.", Timestamp(0))]);
    let acted =
        ok(collect(&brain, ctx).await).iter().any(|e| matches!(e, BrainEvent::Intent { intent: Intent::Act { .. } }));
    assert!(acted, "the model called the tool");
}

// ---------------------------------------------------------------------------------------------
// Through Azure / Microsoft Foundry (D-115)
// ---------------------------------------------------------------------------------------------

const ENTRA_TOKEN: &str = "eyJ0eXAi-entra-token-never-shown-6d1f";

fn on_azure(fixtures: &Arc<Fixtures>) -> OpenAiBrain {
    let session = breacher_contracts::CloudSession::Bearer { token: Secret::new(ENTRA_TOKEN), expires_at: None };
    OpenAiBrain::with_transport(
        Arc::new(OneAccount(Credential::CloudSession(session))),
        OpenAiConfig::azure("https://my-res.openai.azure.com/", "gpt-team"),
        fixtures.clone(),
    )
}

#[tokio::test]
async fn azure_takes_the_entra_token_and_the_deployment_and_its_reasoning_is_its_own() {
    let fixtures = Fixtures::with(vec![fixture("tool_call.sse")]);
    let events = ok(collect(&on_azure(&fixtures), Context { account: azure(), ..hello() }).await);
    let sent = &fixtures.sent()[0];
    assert_eq!(sent.url, "https://my-res.openai.azure.com/openai/v1/responses");
    assert_eq!(sent.key.as_deref(), Some(format!("Bearer {ENTRA_TOKEN}").as_str()));
    assert!(sent.key_sensitive);
    let body = sent.body.as_ref().unwrap();
    assert_eq!((body["model"].as_str(), body["store"].as_bool()), (Some("gpt-team"), Some(false)));
    let tags: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            BrainEvent::Reasoning { provider, .. } => Some(provider.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tags, ["azure"], "Azure's encrypted reasoning goes back only to Azure");
    assert!(events.iter().any(|e| matches!(e, BrainEvent::Usage { usage } if usage.cost_micro_usd.is_none())));
}

#[tokio::test]
async fn azure_is_checked_with_a_short_request_and_lists_no_deployments() {
    let fixtures = Fixtures::with(vec![Canned { status: 200, body: b"{}".to_vec() }]);
    on_azure(&fixtures).verify(&azure()).await.unwrap();
    let sent = &fixtures.sent()[0];
    assert_eq!(sent.body.as_ref().unwrap()["max_output_tokens"], 16);
    let missing = json!({ "error": { "code": "DeploymentNotFound", "message": "The API deployment for this resource does not exist." } });
    let fixtures = Fixtures::with(vec![http_error(404, missing)]);
    let err = on_azure(&fixtures).verify(&azure()).await.unwrap_err();
    assert!(err.to_string().contains("deployment for this resource does not exist"), "{err}");
    assert!(on_azure(&Fixtures::with(vec![])).list_models(&azure()).await.is_err());
}

#[test]
fn an_endpoint_that_isnt_azures_never_gets_the_token() {
    let credentials: Arc<dyn Credentials> = Arc::new(OneAccount(Credential::ApiKey(Secret::new(KEY))));
    for bad in ["https://evil.com", "http://my-res.openai.azure.com", "https://my-res.openai.azure.com.evil.com"] {
        assert!(OpenAiBrain::new(credentials.clone(), OpenAiConfig::azure(bad, "d")).is_err(), "{bad}");
    }
}
