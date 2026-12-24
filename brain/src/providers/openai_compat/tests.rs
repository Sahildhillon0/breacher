//! Tests for [`OpenAiCompatBrain`] against recorded SSE fixtures. No test here touches the
//! network except `live_local_tool_loop`, which is `#[ignore]`d and run by hand.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};

use breacher_contracts::conformance::brain::run;
use breacher_contracts::{
    AccountInfo, AccountRef, Action, ActionId, ActionRequest, Brain, BrainError, BrainEvent, Content, Context,
    Credential, Credentials, CredentialsError, Intent, KnowledgeAction, Limits, Message, Primer, ProviderId, Role,
    SandboxAction, SandboxActionKind, Secret, SessionId, SourceId, Timestamp, ToolSpec, Usage,
};

use super::{ModelInfo, OpenAiCompatBrain, OpenAiCompatConfig};
use crate::providers::common::transport::is_loopback;
use crate::providers::common::transport::{Method, Request, Response, Transport};

const KEY: &str = "sk-test-openai-compat-key-5555";
const LOCAL_URL: &str = "http://localhost:1234/v1";

struct Canned {
    status: u16,
    body: Vec<u8>,
    /// The `Retry-After` header, when the test server sends one.
    retry_after: Option<String>,
}

#[derive(Debug, Clone)]
struct Sent {
    method: Method,
    url: String,
    authorization: Option<String>,
    headers: Vec<(String, String)>,
    body: Option<Value>,
}

#[derive(Default)]
struct Fixtures {
    responses: Mutex<VecDeque<Result<Canned, String>>>,
    sent: Mutex<Vec<Sent>>,
}

impl Fixtures {
    fn with(responses: Vec<Result<Canned, String>>) -> Arc<Self> {
        Arc::new(Self { responses: Mutex::new(responses.into()), sent: Mutex::default() })
    }

    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl Transport for Fixtures {
    async fn send(&self, request: Request) -> Result<Response, String> {
        self.sent.lock().unwrap().push(Sent {
            method: request.method,
            url: request.url.clone(),
            authorization: request.headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string),
            headers: request
                .headers
                .iter()
                .filter(|(name, _)| name.as_str() != "authorization")
                .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or_default().to_string()))
                .collect(),
            body: request.body.as_deref().map(|b| serde_json::from_slice(b).unwrap()),
        });
        let canned = self.responses.lock().unwrap().pop_front().expect("a canned response")?;
        let chunks: Vec<Result<Bytes, String>> = canned.body.chunks(5).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        Ok(Response {
            status: canned.status,
            retry_after: canned.retry_after,
            body: futures::stream::iter(chunks).boxed(),
        })
    }
}

fn fixture(name: &str) -> Result<Canned, String> {
    let path = format!("{}/src/providers/openai_compat/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    Ok(Canned {
        retry_after: None,
        status: 200,
        body: std::fs::read(&path).unwrap_or_else(|_| panic!("fixture {path}")),
    })
}

/// One account, with the credential given.
struct OneAccount(AccountRef, Credential);

#[async_trait]
impl Credentials for OneAccount {
    async fn list(&self, _provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        Ok(Vec::new())
    }
    async fn get(&self, account: &AccountRef) -> Result<Credential, CredentialsError> {
        if account == &self.0 { Ok(self.1.clone()) } else { Err(CredentialsError::NotFound(account.clone())) }
    }
    async fn default_account(&self, _provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        Ok(Some(self.0.clone()))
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
        Err(CredentialsError::Unsupported("not needed by the brain".into()))
    }
}

fn local() -> AccountRef {
    AccountRef::new("local", "default")
}

fn local_brain(fixtures: &Arc<Fixtures>) -> OpenAiCompatBrain {
    OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::Local { base_url: format!("{LOCAL_URL}/") })),
        OpenAiCompatConfig::new("local", "qwen3-8b"),
        fixtures.clone(),
    )
}

fn context(messages: Vec<Message>) -> Context {
    Context {
        session: SessionId::new("s1"),
        account: local(),
        model: None,
        instructions: "You are Breacher.".into(),
        primer: Primer::default(),
        messages,
        sandbox_actions: SandboxActionKind::ALL.into_iter().filter(|k| !k.needs_proxy()).collect(),
        knowledge_tools: vec![ToolSpec {
            source: SourceId::new("notes"),
            name: "search".into(),
            description: "Search notes.".into(),
            input_schema: json!({ "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] }),
            mutating: false,
        }],
        planning: false,
        subagents: true,
        limits: Limits::default(),
    }
}

fn hello() -> Context {
    context(vec![Message::text(Role::User, "hello", Timestamp(0))])
}

async fn collect(brain: &OpenAiCompatBrain, context: Context) -> Vec<Result<BrainEvent, BrainError>> {
    brain.think(context).await.expect("think").collect().await
}

fn ok(items: Vec<Result<BrainEvent, BrainError>>) -> Vec<BrainEvent> {
    items.into_iter().map(|i| i.expect("no error")).collect()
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

fn act(id: &str, action: Action) -> Intent {
    Intent::Act { request: ActionRequest { id: ActionId::new(id), action, reason: None } }
}

fn exec(command: &str) -> Action {
    Action::Sandbox {
        action: SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: false },
    }
}

const LOCAL_USAGE: BrainEvent = BrainEvent::Usage {
    usage: Usage { input_tokens: 120, output_tokens: 30, cached_tokens: 0, cost_micro_usd: Some(0) },
};

// ---------------------------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn plain_text_streams_then_says_and_finishes() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let events = ok(collect(&local_brain(&fixtures), hello()).await);
    assert_eq!(
        events,
        vec![
            BrainEvent::TextDelta { text: "Hello".into() },
            BrainEvent::TextDelta { text: " there.".into() },
            BrainEvent::Intent { intent: Intent::Say { text: "Hello there.".into() } },
            BrainEvent::Intent { intent: Intent::Done { summary: "done".into() } },
            LOCAL_USAGE,
        ]
    );
}

#[tokio::test]
async fn a_streamed_tool_call_becomes_an_act() {
    let fixtures = Fixtures::with(vec![fixture("tool_call.sse")]);
    let events = ok(collect(&local_brain(&fixtures), hello()).await);
    assert_eq!(intents(&events), vec![Intent::Say { text: "Let me look.".into() }, act("call_1", exec("ls -la"))]);
}

#[tokio::test]
async fn parallel_tool_calls_route_to_sandbox_and_knowledge() {
    let fixtures = Fixtures::with(vec![fixture("parallel_tool_calls.sse")]);
    let events = ok(collect(&local_brain(&fixtures), hello()).await);
    let search = Action::Knowledge {
        action: KnowledgeAction::Call {
            source: SourceId::new("notes"),
            tool: "search".into(),
            args: json!({ "query": "build notes" }),
        },
    };
    assert_eq!(intents(&events), vec![act("call_1", exec("cargo test")), act("call_2", search)]);
}

#[tokio::test]
async fn a_whole_call_finishing_with_stop_and_no_done_marker_still_acts() {
    let fixtures = Fixtures::with(vec![fixture("whole_call_stop.sse")]);
    let events = ok(collect(&local_brain(&fixtures), hello()).await);
    assert_eq!(intents(&events), vec![act("call_9", exec("pwd"))]);
    assert_eq!(events.last(), Some(&LOCAL_USAGE));
}

#[tokio::test]
async fn the_output_limit_says_what_arrived_and_never_runs_a_cut_off_call() {
    let fixtures = Fixtures::with(vec![fixture("length.sse")]);
    let events = ok(collect(&local_brain(&fixtures), hello()).await);
    assert_eq!(
        intents(&events),
        vec![Intent::Say { text: "Partial an".into() }, Intent::Done { summary: "stopped: output limit".into() }]
    );
}

#[tokio::test]
async fn missing_call_ids_get_unique_ones() {
    // Two steps of one session: no id comes back (an editor and a resumed session go by it).
    let fixtures = Fixtures::with(vec![fixture("no_ids.sse"), fixture("no_ids.sse")]);
    let brain = local_brain(&fixtures);
    let mut ids = std::collections::HashSet::new();
    for _ in 0..2 {
        let events = ok(collect(&brain, hello()).await);
        assert_eq!(actions(&events), [exec("ls"), exec("pwd")]);
        for intent in intents(&events) {
            let Intent::Act { request } = intent else { panic!("{intent:?}") };
            assert!(crate::providers::common::ids::fits(request.id.as_str()), "{}", request.id);
            ids.insert(request.id.to_string());
        }
    }
    assert_eq!(ids.len(), 4, "{ids:?}");
}

/// A stream of these deltas, with `finish` as its finish reason when there is one, then `[DONE]`.
fn stream(deltas: &[Value], finish: Option<&str>) -> Result<Canned, String> {
    let mut chunks: Vec<Value> =
        deltas.iter().map(|delta| json!({ "choices": [{ "index": 0, "delta": delta }] })).collect();
    if let Some(reason) = finish {
        chunks.push(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] }));
    }
    chunks.push(json!({ "choices": [], "usage": { "prompt_tokens": 120, "completion_tokens": 30 } }));
    let body: String = chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect();
    Ok(Canned { retry_after: None, status: 200, body: format!("{body}data: [DONE]\n\n").into_bytes() })
}

fn actions(events: &[BrainEvent]) -> Vec<Action> {
    let acts = intents(events).into_iter().filter_map(|intent| match intent {
        Intent::Act { request } => Some(request.action),
        _ => None,
    });
    acts.collect()
}

#[tokio::test]
async fn whole_calls_with_no_index_or_one_shared_index_stay_apart() {
    let call = |index: Option<u64>, id: Option<&str>, arguments: &str| {
        let mut piece = json!({ "function": { "name": "exec", "arguments": arguments } });
        if let Some(index) = index {
            piece["index"] = json!(index);
        }
        if let Some(id) = id {
            piece["id"] = json!(id);
        }
        piece
    };
    let (ls, pwd) = ("{\"command\":\"ls\"}", "{\"command\":\"pwd\"}");
    for index in [None, Some(0)] {
        for (a, b) in [(Some("a"), Some("b")), (None, None)] {
            let pieces = [call(index, a, ls), call(index, b, pwd)];
            let together = vec![json!({ "tool_calls": pieces })];
            let apart: Vec<Value> = pieces.iter().map(|piece| json!({ "tool_calls": [piece] })).collect();
            for deltas in [together, apart] {
                let fixtures = Fixtures::with(vec![stream(&deltas, Some("tool_calls"))]);
                let events = ok(collect(&local_brain(&fixtures), hello()).await);
                assert_eq!(actions(&events), [exec("ls"), exec("pwd")], "index {index:?}, ids {a:?} {b:?}");
            }
        }
    }
}

#[tokio::test]
async fn one_call_in_pieces_stays_one_call_however_the_server_repeats_itself() {
    // A fresh id with every piece, the name with every piece, and an empty piece at the end.
    for index in [json!(0), Value::Null] {
        for repeat_id in [json!("a"), Value::Null] {
            let piece = |arguments: &str| {
                json!({ "tool_calls": [{ "index": index, "id": repeat_id,
                    "function": { "name": "exec", "arguments": arguments } }] })
            };
            let deltas = [piece(""), piece("{\"command\":"), piece("\"ls\"}"), piece("")];
            let fixtures = Fixtures::with(vec![stream(&deltas, Some("tool_calls"))]);
            let events = ok(collect(&local_brain(&fixtures), hello()).await);
            assert_eq!(actions(&events), [exec("ls")], "index {index}, id {repeat_id}");
        }
    }
    let piece = |id: &str, name: Value, arguments: &str| json!({ "tool_calls": [{ "index": 0, "id": id, "function": { "name": name, "arguments": arguments } }] });
    let deltas = [piece("a", json!("exec"), "{\"command\":"), piece("b", Value::Null, "\"ls\"}")];
    let fixtures = Fixtures::with(vec![stream(&deltas, Some("tool_calls"))]);
    assert_eq!(actions(&ok(collect(&local_brain(&fixtures), hello()).await)), [exec("ls")]);
    // Pieces of two calls, mixed, and out of order.
    let piece = |index: u64, name: Value, arguments: &str| json!({ "tool_calls": [{ "index": index, "function": { "name": name, "arguments": arguments } }] });
    let deltas = [
        piece(1, json!("exec"), "{\"command\":"),
        piece(0, json!("exec"), "{\"command\":"),
        piece(1, Value::Null, "\"pwd\"}"),
        piece(0, Value::Null, "\"ls\"}"),
    ];
    let fixtures = Fixtures::with(vec![stream(&deltas, Some("tool_calls"))]);
    assert_eq!(actions(&ok(collect(&local_brain(&fixtures), hello()).await)), [exec("ls"), exec("pwd")]);
}

#[tokio::test]
async fn an_answer_with_nothing_in_it_is_said_not_passed_off_as_done() {
    let thought = [json!({ "reasoning": "Hmm." })];
    // To the user's own message: an error.
    let fixtures = Fixtures::with(vec![stream(&thought, Some("stop"))]);
    let items = collect(&local_brain(&fixtures), hello()).await;
    assert!(matches!(items.last(), Some(Err(BrainError::Provider(why))) if why.contains("no text")), "{items:?}");
    assert!(items.contains(&Ok(LOCAL_USAGE)), "its usage is still counted");
    // After a tool's result, the model may have had nothing to add: the turn ends, but not as "done".
    let observation = breacher_contracts::Observation::new(
        ActionId::new("c1"),
        breacher_contracts::Outcome::Text { content: "ok".into() },
    );
    let mut worked = hello();
    let request = ActionRequest { id: ActionId::new("c1"), action: exec("ls"), reason: None };
    for (role, content) in
        [(Role::Agent, Content::Action { request }), (Role::Observation, Content::Observation { observation })]
    {
        worked.messages.push(Message { role, content, at: Timestamp(0) });
    }
    let fixtures = Fixtures::with(vec![stream(&thought, Some("stop"))]);
    let events = ok(collect(&local_brain(&fixtures), worked).await);
    assert!(matches!(&intents(&events)[..], [Intent::Done { summary }] if summary.starts_with("stopped: ")));
}

#[tokio::test]
async fn done_without_a_finish_reason_is_not_a_finished_answer() {
    let fixtures = Fixtures::with(vec![stream(&[json!({ "role": "assistant", "content": "" })], None)]);
    let items = collect(&local_brain(&fixtures), hello()).await;
    assert!(matches!(items.last(), Some(Err(BrainError::Network(why))) if why.contains("ended before")), "{items:?}");
    // With text before it, the text is kept and the user hears that it may not be all.
    let fixtures = Fixtures::with(vec![stream(&[json!({ "content": "Half an" })], None)]);
    let items = collect(&local_brain(&fixtures), hello()).await;
    let said = BrainEvent::Intent { intent: Intent::Say { text: "Half an".into() } };
    let [.., Ok(text), Ok(usage), Err(BrainError::Network(why))] = &items[..] else { panic!("{items:?}") };
    assert_eq!((text, usage), (&said, &LOCAL_USAGE));
    assert!(why.contains("may be cut short"), "{why}");
}

#[tokio::test]
async fn a_refusal_is_said() {
    let deltas = [json!({ "content": "Hm." }), json!({ "refusal": "I can't" }), json!({ "refusal": " help." })];
    let fixtures = Fixtures::with(vec![stream(&deltas, Some("stop"))]);
    let events = ok(collect(&local_brain(&fixtures), hello()).await);
    assert!(events.contains(&BrainEvent::TextDelta { text: "\n\nI can't".into() }), "{events:?}");
    assert_eq!(intents(&events)[0], Intent::Say { text: "Hm.\n\nI can't help.".into() });
}

#[tokio::test]
async fn an_error_chunk_with_its_message_at_the_top_ends_the_stream() {
    let body = format!("data: {}\n\n", json!({ "object": "error", "message": "engine died", "code": 500 }));
    let fixtures = Fixtures::with(vec![Ok(Canned { retry_after: None, status: 200, body: body.into_bytes() })]);
    let items = collect(&local_brain(&fixtures), hello()).await;
    assert_eq!(items, [Err(BrainError::Provider("engine died".into()))]);
}

#[tokio::test]
async fn broken_streams_end_in_one_clear_error() {
    for (name, expected) in [
        ("content_filter.sse", "filtered"),
        ("stream_error.sse", "model unloaded"),
        ("malformed.sse", "malformed"),
        ("truncated.sse", "ended before"),
    ] {
        let fixtures = Fixtures::with(vec![fixture(name)]);
        let items = collect(&local_brain(&fixtures), hello()).await;
        let errors: Vec<_> = items.iter().filter_map(|i| i.as_ref().err()).collect();
        assert_eq!(errors.len(), 1, "{name}: {items:?}");
        assert!(errors[0].to_string().contains(expected), "{name}: {}", errors[0]);
        assert!(items.last().unwrap().is_err(), "{name}: the error ends the stream");
        assert!(!items.iter().any(|i| matches!(i, Ok(BrainEvent::Intent { intent: Intent::Act { .. } }))), "{name}");
    }
}

#[tokio::test]
async fn a_call_it_cant_run_goes_back_to_the_model_as_its_error_and_the_turn_goes_on() {
    for (name, tool, why) in [
        ("unknown_tool.sse", "rm_everything", "isn't offered now"),
        ("invalid_arguments.sse", "exec", "must be a string"),
        ("broken_arguments.sse", "exec", "weren't valid JSON"),
    ] {
        let fixtures = Fixtures::with(vec![fixture(name)]);
        let items = collect(&local_brain(&fixtures), hello()).await;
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

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_local_request_goes_to_the_account_url_without_auth() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    collect(&local_brain(&fixtures), hello()).await;
    let sent = fixtures.sent().remove(0);
    assert_eq!(sent.method, Method::Post);
    assert_eq!(sent.url, "http://localhost:1234/v1/chat/completions");
    assert!(sent.authorization.is_none());
    let body = sent.body.unwrap();
    assert_eq!(body["model"], "qwen3-8b");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({ "include_usage": true }));
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["messages"][0], json!({ "role": "system", "content": "You are Breacher." }));
    assert_eq!(body["messages"][1], json!({ "role": "user", "content": "hello" }));
    let names: Vec<_> =
        body["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "exec",
            "read_file",
            "write_file",
            "edit_file",
            "list_dir",
            "job_status",
            "job_output",
            "job_stop",
            "diagnostics",
            "find_definition",
            "find_references",
            "hover",
            "repo_map",
            "notes__search",
            "spawn_agent"
        ]
    );
    assert_eq!(body["tools"][0]["type"], "function");
}

#[tokio::test]
async fn a_key_account_uses_the_configured_url_with_a_bearer_header() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let account = AccountRef::new("compat", "work");
    let mut config = OpenAiCompatConfig::new("compat", "some-model");
    config.base_url = Some("https://llm.example.com/v1".into());
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(account.clone(), Credential::ApiKey(Secret::new(KEY)))),
        config,
        fixtures.clone(),
    );
    let mut ctx = hello();
    ctx.account = account;
    let items = collect(&brain, ctx).await;
    assert!(items.iter().all(Result::is_ok));
    let sent = fixtures.sent().remove(0);
    assert_eq!(sent.url, "https://llm.example.com/v1/chat/completions");
    assert_eq!(sent.authorization.as_deref(), Some(format!("Bearer {KEY}").as_str()));
    let usage = items.into_iter().filter_map(Result::ok).find_map(|e| match e {
        BrainEvent::Usage { usage } => Some(usage),
        _ => None,
    });
    assert_eq!(usage.unwrap().cost_micro_usd, None, "a hosted server's price is never guessed");
}

#[tokio::test]
async fn a_key_is_never_sent_over_plain_http_to_another_machine() {
    let fixtures = Fixtures::with(vec![]);
    let account = AccountRef::new("compat", "work");
    let mut config = OpenAiCompatConfig::new("compat", "m");
    config.base_url = Some("http://192.168.1.20:8080/v1".into());
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(account.clone(), Credential::ApiKey(Secret::new(KEY)))),
        config,
        fixtures.clone(),
    );
    let mut ctx = hello();
    ctx.account = account;
    let err = brain.think(ctx).await.err().unwrap();
    assert!(matches!(&err, BrainError::Auth(m) if m.contains("plain http")), "{err}");
    assert!(fixtures.sent().is_empty());
}

#[test]
fn loopback_hosts_are_recognised() {
    for url in ["http://localhost:1234/v1", "http://127.0.0.1:11434/v1", "http://[::1]:8080/v1", "http://LOCALHOST/v1"]
    {
        assert!(is_loopback(url), "{url}");
    }
    for url in [
        "http://192.168.1.2/v1",
        "http://localhost.example.com/v1",
        "http://example.com/v1",
        "http://127.evil.example/v1",
        "http://[::2]/v1",
    ] {
        assert!(!is_loopback(url), "{url}");
    }
}

#[tokio::test]
async fn a_tool_loop_history_is_sent_in_chat_format() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let at = Timestamp(0);
    let request = ActionRequest { id: ActionId::new("call_1"), action: exec("ls"), reason: None };
    let observation = breacher_contracts::Observation::new(
        ActionId::new("call_1"),
        breacher_contracts::Outcome::Exec { exit_code: Some(0), stdout: "a.rs".into(), stderr: String::new() },
    );
    let messages = vec![
        Message::text(Role::User, "list", at),
        Message { role: Role::Agent, content: Content::Action { request }, at },
        Message { role: Role::Observation, content: Content::Observation { observation }, at },
    ];
    collect(&local_brain(&fixtures), context(messages)).await;
    let body = fixtures.sent().remove(0).body.unwrap();
    assert_eq!(
        body["messages"][2]["tool_calls"][0]["function"],
        json!({ "name": "exec", "arguments": "{\"command\":\"ls\"}" })
    );
    assert_eq!(body["messages"][3]["role"], "tool");
    assert_eq!(body["messages"][3]["tool_call_id"], "call_1");
}

#[tokio::test]
async fn a_long_history_is_trimmed() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let at = Timestamp(0);
    let mut messages = Vec::new();
    for i in 0..20 {
        messages.push(Message::text(Role::User, format!("question {i} {}", "x".repeat(2000)), at));
        messages.push(Message::text(Role::Agent, format!("answer {i}"), at));
    }
    messages.push(Message::text(Role::User, "last question", at));
    let mut config = OpenAiCompatConfig::new("local", "qwen3-8b");
    config.context_window = 8_000;
    config.max_output_tokens = 1_000;
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::Local { base_url: LOCAL_URL.into() })),
        config,
        fixtures.clone(),
    );
    collect(&brain, context(messages)).await;
    let all = fixtures.sent().remove(0).body.unwrap()["messages"].to_string();
    assert!(all.contains("trimmed to fit") && all.contains("last question") && !all.contains("question 0 "));
}

// ---------------------------------------------------------------------------------------------
// Errors, models, credentials
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_unreachable_local_server_says_what_to_check() {
    let fixtures = Fixtures::with(vec![Err("error sending request: connection refused".into())]);
    let err = local_brain(&fixtures).think(hello()).await.err().unwrap();
    let BrainError::Network(message) = &err else { panic!("{err:?}") };
    assert!(message.contains("http://localhost:1234/v1") && message.contains("running"), "{message}");
}

#[tokio::test]
async fn http_errors_map_to_brain_errors() {
    let body = |m: &str| serde_json::to_vec(&json!({ "error": { "message": m } })).unwrap();
    for (status, message, expected) in [
        (401_u16, "bad key", "authentication failed"),
        (404, "model not found", "not found"),
        (400, "maximum context length is 8192 tokens", "context too large"),
        (500, "boom", "HTTP 500"),
    ] {
        let fixtures = Fixtures::with(vec![Ok(Canned { retry_after: None, status, body: body(message) })]);
        let err = local_brain(&fixtures).think(hello()).await.err().unwrap();
        assert!(err.to_string().contains(expected), "{status}: {err}");
    }
}

/// Review S2: a model that can't use tools gets a hint, not the server's raw error.
#[tokio::test]
async fn a_model_without_tools_is_explained() {
    let fixtures = Fixtures::with(vec![Ok(Canned {
        retry_after: None,
        status: 400,
        body: br#"{"error":"registry.ollama.ai/library/qwen-uncensored does not support tools"}"#.to_vec(),
    })]);
    let err = local_brain(&fixtures).think(hello()).await.err().unwrap();
    assert_eq!(
        err.to_string(),
        "provider error: `qwen3-8b` can't use tools. Pick a tool-capable model (e.g. gpt-oss, qwen2.5/3, llama3.1+)."
    );
}

#[tokio::test]
async fn list_models_reads_ids_and_what_the_server_says_about_them() {
    let fixtures = Fixtures::with(vec![fixture("models_local.json"), fixture("models_rich.json")]);
    let brain = local_brain(&fixtures);
    let local_models = brain.list_models(&local()).await.unwrap();
    assert_eq!(
        local_models,
        vec![
            ModelInfo { id: "qwen3-8b".into(), supports_tools: None, free: None },
            ModelInfo { id: "llama-3.2-3b-instruct".into(), supports_tools: None, free: None },
        ]
    );
    let rich = brain.list_models(&local()).await.unwrap();
    assert_eq!(
        rich,
        vec![
            ModelInfo { id: "vendor/tool-model".into(), supports_tools: Some(true), free: Some(false) },
            ModelInfo { id: "vendor/free-model:free".into(), supports_tools: Some(false), free: Some(true) },
            ModelInfo { id: "vendor/zero-priced".into(), supports_tools: Some(true), free: Some(true) },
        ]
    );
    let sent = fixtures.sent();
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(sent[0].url, "http://localhost:1234/v1/models");
}

#[test]
fn a_list_says_a_models_limits_in_each_providers_own_words() {
    let limits = |model: Value| {
        let limits = super::parse_limits(&model);
        (limits.context_window, limits.max_output_tokens)
    };
    let openrouter = json!({ "id": "m", "context_length": 131_072,
        "top_provider": { "context_length": 65_536, "max_completion_tokens": 8_192 } });
    assert_eq!(limits(openrouter), (Some(65_536), Some(8_192)), "the provider it goes to may have less");
    let unsaid = json!({ "context_length": 131_072, "top_provider": { "context_length": null } });
    assert_eq!(limits(unsaid), (Some(131_072), None));
    let groq = json!({ "context_window": 8_192, "max_completion_tokens": 4_096 });
    assert_eq!(limits(groq), (Some(8_192), Some(4_096)));
    assert_eq!(limits(json!({ "max_context_length": 32_768 })), (Some(32_768), None), "Mistral");
    assert_eq!(limits(json!({ "max_model_len": 200_000 })), (Some(200_000), None), "vLLM");
    assert_eq!(limits(json!({ "id": "m", "context_length": 0 })), (None, None));
}

#[tokio::test]
async fn model_limits_come_from_the_list_and_are_unknown_for_a_model_not_in_it() {
    let list = json!({ "data": [{ "id": "a", "context_window": 8_192 }, { "id": "b", "context_window": 32_768 }] });
    let fixtures = Fixtures::with(vec![json_canned(200, list.clone()), json_canned(200, list)]);
    let (brain, account) = keyed("groq", OpenAiCompatConfig::groq("b"), &fixtures);
    assert_eq!(brain.model_limits(&account, "b").await.unwrap().context_window, Some(32_768));
    assert_eq!(brain.model_limits(&account, "c").await.unwrap(), crate::ModelLimits::default());
}

/// A hosted model whose real window is small still gets a request: the default answer size is
/// halved to fit, and what can't fit names a remedy that applies to it.
#[tokio::test]
async fn a_small_hosted_model_keeps_room_for_the_conversation() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let mut config = OpenAiCompatConfig::groq("small");
    config.context_window = 16_384;
    let (brain, account) = keyed("groq", config, &fixtures);
    let mut ctx = hello();
    ctx.account = account.clone();
    ok(collect(&brain, ctx.clone()).await);
    assert_eq!(fixtures.sent()[0].body.as_ref().unwrap()["max_tokens"], 8_192);
    let mut config = OpenAiCompatConfig::groq("tiny");
    config.context_window = 1_024;
    let (brain, _) = keyed("groq", config, &fixtures);
    let err = brain.think(ctx).await.err().expect("refused").to_string();
    assert!(err.contains("no room") && err.contains("/model") && !err.contains("OLLAMA"), "{err}");
}

/// A server that takes the request and never answers.
struct Hangs;

#[async_trait]
impl Transport for Hangs {
    async fn send(&self, _request: Request) -> Result<Response, String> {
        std::future::pending().await
    }
}

/// One that starts its answer and never ends it.
struct HangsMidBody;

#[async_trait]
impl Transport for HangsMidBody {
    async fn send(&self, _request: Request) -> Result<Response, String> {
        Ok(Response { status: 200, retry_after: None, body: futures::stream::pending().boxed() })
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_never_lists_its_models_is_given_up_on() {
    for transport in [Arc::new(Hangs) as Arc<dyn Transport>, Arc::new(HangsMidBody)] {
        let account = AccountRef::new("openrouter", "default");
        let brain = OpenAiCompatBrain::with_transport(
            Arc::new(OneAccount(account.clone(), Credential::ApiKey(Secret::new(KEY)))),
            OpenAiCompatConfig::openrouter("m"),
            transport,
        );
        let started = tokio::time::Instant::now();
        assert!(matches!(brain.list_models(&account).await, Err(BrainError::Network(_))));
        assert!(matches!(brain.verify(&account).await, Err(BrainError::Network(_))), "the key check too");
        assert!(started.elapsed() <= super::LIST_TIMEOUT * 2, "{:?}", started.elapsed());
    }
}

#[test]
fn only_servers_that_may_be_the_users_own_get_the_long_read_timeout() {
    let secs = |config: OpenAiCompatConfig| config.read_timeout.as_secs();
    let hosted = [
        OpenAiCompatConfig::mistral("m"),
        OpenAiCompatConfig::groq("m"),
        OpenAiCompatConfig::opencode_go("m"),
        OpenAiCompatConfig::openrouter("m"),
    ];
    assert_eq!(hosted.map(secs), [300; 4]);
    let own = [
        OpenAiCompatConfig::local("m", crate::Profile::default()),
        OpenAiCompatConfig::custom("https://llm.example.com/v1", "m"),
    ];
    assert_eq!(own.map(secs), [900; 2]);
}

#[tokio::test]
async fn verify_checks_the_model_is_offered() {
    let fixtures = Fixtures::with(vec![fixture("models_local.json"), fixture("models_local.json")]);
    local_brain(&fixtures).verify(&local()).await.expect("qwen3-8b is offered");
    let missing = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::Local { base_url: LOCAL_URL.into() })),
        OpenAiCompatConfig::new("local", "gpt-oss-120b"),
        fixtures.clone(),
    );
    let err = missing.verify(&local()).await.unwrap_err();
    assert!(
        err.to_string().contains("doesn't offer the model `gpt-oss-120b`") && err.to_string().contains("qwen3-8b"),
        "{err}"
    );
}

#[tokio::test]
async fn account_problems_are_auth_errors_and_nothing_is_sent() {
    let fixtures = Fixtures::with(vec![]);
    let brain = local_brain(&fixtures);
    let mut wrong = hello();
    wrong.account = AccountRef::new("local", "missing");
    assert!(matches!(brain.think(wrong).await.err(), Some(BrainError::Auth(_))));
    let mut other = hello();
    other.account = AccountRef::new("anthropic", "default");
    assert!(matches!(brain.think(other).await.err(), Some(BrainError::Auth(_))));
    let no_url = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::ApiKey(Secret::new(KEY)))),
        OpenAiCompatConfig::new("local", "m"),
        fixtures.clone(),
    );
    assert!(matches!(no_url.think(hello()).await.err(), Some(BrainError::Auth(m)) if m.contains("no server URL")));
    assert!(fixtures.sent().is_empty());
}

#[tokio::test]
async fn debug_output_never_shows_the_key() {
    let fixtures = Fixtures::with(vec![]);
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::ApiKey(Secret::new(KEY)))),
        OpenAiCompatConfig::new("local", "m"),
        fixtures,
    );
    assert!(!format!("{brain:?}").contains(KEY));
}

const OPENROUTER_TOKEN: &str = "sk-or-v1-signed-in-test-key-81aa";

fn openrouter_brain(fixtures: &Arc<Fixtures>) -> OpenAiCompatBrain {
    let account = AccountRef::new("openrouter", "default");
    let token = Credential::BearerToken { token: Secret::new(OPENROUTER_TOKEN), expires_at: None, refresh: None };
    OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(account, token)),
        OpenAiCompatConfig::openrouter("vendor/tool-model"),
        fixtures.clone(),
    )
}

fn openrouter_context() -> Context {
    let mut ctx = hello();
    ctx.account = AccountRef::new("openrouter", "default");
    ctx
}

#[tokio::test]
async fn openrouter_gets_the_signed_in_key_its_url_and_attribution_headers() {
    let fixtures = Fixtures::with(vec![fixture("openrouter_text.sse")]);
    let items = collect(&openrouter_brain(&fixtures), openrouter_context()).await;
    let sent = fixtures.sent().remove(0);
    assert_eq!(sent.url, "https://openrouter.ai/api/v1/chat/completions");
    assert_eq!(sent.authorization.as_deref(), Some(format!("Bearer {OPENROUTER_TOKEN}").as_str()));
    let header = |name: &str| sent.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
    assert_eq!(header("http-referer").as_deref(), Some("https://github.com/Sahildhillon0/breacher-harness"));
    assert_eq!(header("x-openrouter-title").as_deref(), Some("Breacher"));
    assert!(sent.headers.iter().all(|(_, v)| !v.contains(OPENROUTER_TOKEN)), "the key is only in authorization");
    let usage = items.into_iter().filter_map(Result::ok).find_map(|e| match e {
        BrainEvent::Usage { usage } => Some(usage),
        _ => None,
    });
    assert_eq!(
        usage,
        Some(Usage { input_tokens: 50, output_tokens: 5, cached_tokens: 0, cost_micro_usd: Some(421) }),
        "the reported cost"
    );
}

#[tokio::test]
async fn a_cost_from_a_server_not_known_to_report_one_is_ignored() {
    let fixtures = Fixtures::with(vec![fixture("openrouter_text.sse")]);
    let account = AccountRef::new("compat", "work");
    let mut config = OpenAiCompatConfig::new("compat", "m");
    config.base_url = Some("https://llm.example.com/v1".into());
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(account.clone(), Credential::ApiKey(Secret::new(KEY)))),
        config,
        fixtures.clone(),
    );
    let mut ctx = hello();
    ctx.account = account;
    let usage = collect(&brain, ctx).await.into_iter().filter_map(Result::ok).find_map(|e| match e {
        BrainEvent::Usage { usage } => Some(usage),
        _ => None,
    });
    assert_eq!(usage.unwrap().cost_micro_usd, None);
}

#[tokio::test]
async fn openrouter_verify_checks_the_key_then_the_model() {
    let fixtures = Fixtures::with(vec![
        Ok(Canned {
            retry_after: None,
            status: 200,
            body: br#"{"data":{"label":"breacher","limit":null,"usage":0}}"#.to_vec(),
        }),
        fixture("models_rich.json"),
        Ok(Canned {
            retry_after: None,
            status: 401,
            body: br#"{"error":{"message":"No auth credentials found","code":401}}"#.to_vec(),
        }),
    ]);
    let brain = openrouter_brain(&fixtures);
    let account = AccountRef::new("openrouter", "default");
    brain.verify(&account).await.expect("valid key, offered model");
    let err = brain.verify(&account).await.unwrap_err();
    assert!(matches!(&err, BrainError::Auth(m) if m.contains("No auth credentials")), "{err:?}");
    let sent = fixtures.sent();
    let urls: Vec<_> = sent.iter().map(|s| s.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            "https://openrouter.ai/api/v1/key",
            "https://openrouter.ai/api/v1/models",
            "https://openrouter.ai/api/v1/key"
        ],
        "a rejected key stops before the model list"
    );
}

#[tokio::test]
async fn conforms_with_recorded_streams() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    run(&local_brain(&fixtures), local()).await;
}

/// A local model, for real: the conformance suite, then a two-request tool loop. By hand only,
/// with a server running (LM Studio, Ollama…) and a tool-capable model:
/// `BREACHER_LOCAL_URL=http://localhost:1234/v1 BREACHER_LOCAL_MODEL=qwen3-8b cargo test -p breacher-brain -- --ignored live_local_tool_loop`
#[tokio::test]
#[ignore = "needs a local OpenAI-compatible server"]
async fn live_local_tool_loop() {
    let base_url = std::env::var("BREACHER_LOCAL_URL").unwrap_or_else(|_| LOCAL_URL.to_string());
    let model = std::env::var("BREACHER_LOCAL_MODEL").expect("BREACHER_LOCAL_MODEL");
    let brain = OpenAiCompatBrain::new(
        Arc::new(OneAccount(local(), Credential::Local { base_url })),
        OpenAiCompatConfig::new("local", model),
    )
    .expect("client");
    brain.verify(&local()).await.expect("the server offers the model");
    run(&brain, local()).await;

    let at = Timestamp(0);
    let mut ctx = context(vec![Message::text(
        Role::User,
        "Use the exec tool to run `echo breacher-live-check`, then reply with only its output.",
        at,
    )]);
    ctx.knowledge_tools.clear();
    let mut proposals = Vec::new();
    for item in collect(&brain, ctx.clone()).await {
        match item.expect("request 1") {
            BrainEvent::Intent { intent: Intent::Say { text } } => {
                ctx.messages.push(Message::text(Role::Agent, text, at))
            }
            BrainEvent::Intent { intent: Intent::Act { request } } => {
                ctx.messages.push(Message {
                    role: Role::Agent,
                    content: Content::Action { request: request.clone() },
                    at,
                });
                proposals.push(request);
            }
            _ => {}
        }
    }
    assert!(!proposals.is_empty(), "the model called the tool");
    for request in proposals {
        let observation = breacher_contracts::Observation::new(
            request.id,
            breacher_contracts::Outcome::Exec {
                exit_code: Some(0),
                stdout: "breacher-live-check\n".into(),
                stderr: String::new(),
            },
        );
        ctx.messages.push(Message { role: Role::Observation, content: Content::Observation { observation }, at });
    }
    let items = collect(&brain, ctx).await;
    assert!(items.iter().all(Result::is_ok), "request 2 failed: {items:?}");
}

fn keyed(provider: &str, config: OpenAiCompatConfig, fixtures: &Arc<Fixtures>) -> (OpenAiCompatBrain, AccountRef) {
    let account = AccountRef::new(provider, "default");
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(account.clone(), Credential::ApiKey(Secret::new(KEY)))),
        config,
        fixtures.clone(),
    );
    (brain, account)
}

#[tokio::test]
async fn mistral_gets_nine_character_ids_an_assistant_before_the_user_and_no_stream_options() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let (brain, account) = keyed("mistral", OpenAiCompatConfig::mistral("mistral-large-latest"), &fixtures);
    let at = Timestamp(0);
    let request =
        ActionRequest { id: ActionId::new("toolu_01A09q90qw90lq917835lq9"), action: exec("ls"), reason: None };
    let observation = breacher_contracts::Observation::new(
        ActionId::new("toolu_01A09q90qw90lq917835lq9"),
        breacher_contracts::Outcome::Exec { exit_code: Some(0), stdout: "a.rs".into(), stderr: String::new() },
    );
    let mut ctx = context(vec![
        Message::text(Role::User, "list", at),
        Message { role: Role::Agent, content: Content::Action { request }, at },
        Message { role: Role::Observation, content: Content::Observation { observation }, at },
        Message::text(Role::User, "and now?", at),
    ]);
    ctx.account = account;
    collect(&brain, ctx).await;
    let sent = fixtures.sent().remove(0);
    assert_eq!(sent.url, "https://api.mistral.ai/v1/chat/completions");
    let body = sent.body.unwrap();
    assert!(body.get("stream_options").is_none(), "Mistral has no stream_options");
    let id = body["messages"][2]["tool_calls"][0]["id"].as_str().unwrap();
    assert!(id.len() == 9 && id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    assert_eq!(body["messages"][3]["tool_call_id"], id);
    assert_eq!(body["messages"][4]["role"], "assistant", "never a user right after a tool result");
    assert_eq!(body["messages"][5]["role"], "user");
}

#[tokio::test]
async fn groq_usage_in_x_groq_is_counted_and_priced() {
    let fixtures = Fixtures::with(vec![fixture("groq_usage.sse")]);
    let (brain, account) = keyed("groq", OpenAiCompatConfig::groq("openai/gpt-oss-20b"), &fixtures);
    let mut ctx = hello();
    ctx.account = account;
    let usage = ok(collect(&brain, ctx).await).into_iter().find_map(|e| match e {
        BrainEvent::Usage { usage } => Some(usage),
        _ => None,
    });
    assert_eq!(
        usage,
        Some(Usage { input_tokens: 1_000, output_tokens: 100, cached_tokens: 0, cost_micro_usd: Some(206) })
    );
    let sent = fixtures.sent().remove(0);
    assert_eq!(sent.url, "https://api.groq.com/openai/v1/chat/completions");
    assert_eq!(sent.body.unwrap()["stream_options"], json!({ "include_usage": true }));
}

#[tokio::test]
async fn mistral_says_which_models_call_functions_and_custom_servers_cost_nothing_known() {
    let fixtures = Fixtures::with(vec![fixture("models_mistral.json")]);
    let (brain, account) = keyed("mistral", OpenAiCompatConfig::mistral("mistral-large-latest"), &fixtures);
    let models = brain.list_models(&account).await.unwrap();
    assert_eq!(
        models.iter().map(|m| (m.id.as_str(), m.supports_tools)).collect::<Vec<_>>(),
        [("mistral-large-latest", Some(true)), ("mistral-embed", Some(false)),]
    );
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let (brain, account) = keyed("custom", OpenAiCompatConfig::custom("https://llm.example.com/v1", "m"), &fixtures);
    let mut ctx = hello();
    ctx.account = account;
    let usage = ok(collect(&brain, ctx).await).into_iter().find_map(|e| match e {
        BrainEvent::Usage { usage } => Some(usage),
        _ => None,
    });
    assert_eq!(usage.unwrap().cost_micro_usd, None, "never guessed");
    assert_eq!(fixtures.sent()[0].url, "https://llm.example.com/v1/chat/completions");
}

#[tokio::test]
async fn opencode_go_lists_its_chat_models_with_tools_and_thinks_at_its_go_url() {
    let fixtures = Fixtures::with(vec![fixture("models_opencode_go.json"), fixture("text.sse")]);
    let (brain, account) = keyed("opencode-go", OpenAiCompatConfig::opencode_go("kimi-k3"), &fixtures);
    let models = brain.list_models(&account).await.unwrap();
    // Decision and embedding models are listed by Go but can't act for the agent, nor can
    // a model that trains on requests; the free tier (outside the plan) is offered.
    assert_eq!(
        models.iter().map(|m| (m.id.as_str(), m.supports_tools)).collect::<Vec<_>>(),
        [
            ("kimi-k3", Some(true)),
            ("minimax-m3", Some(true)),
            ("subq-savant-1.4-free", Some(true)),
            ("beam-contributor", Some(false)),
            ("trainer-paid", Some(false)),
            ("jev-1.14", Some(false)),
            ("text-embedding-3-small", Some(false)),
        ]
    );
    let mut ctx = hello();
    ctx.account = account;
    let usage = ok(collect(&brain, ctx).await).into_iter().find_map(|e| match e {
        BrainEvent::Usage { usage } => Some(usage),
        _ => None,
    });
    assert_eq!(usage.unwrap().cost_micro_usd, None, "the plan's usage, never a guessed price");
    let sent = fixtures.sent();
    assert_eq!(sent[0].url, "https://opencode.ai/inference/go/openai/v1/models");
    assert_eq!(sent[1].url, "https://opencode.ai/inference/go/openai/v1/chat/completions");
    assert_eq!(sent[1].authorization.as_deref(), Some(format!("Bearer {KEY}").as_str()), "the Go key, as a bearer");
    let session =
        |sent: &Sent| sent.headers.iter().find(|(name, _)| name == "x-opencode-session").map(|(_, v)| v.clone());
    assert_eq!(session(&sent[1]).as_deref(), Some("s1"), "Go routes each conversation by its session id");
    assert_eq!(session(&sent[0]), None, "listing the models needs none");
}

/// No session yet: an empty id must not be sent, since Go answers an empty header with 400.
#[tokio::test]
async fn opencode_go_sends_no_session_header_when_the_id_is_empty() {
    let fixtures = Fixtures::with(vec![fixture("text.sse")]);
    let (brain, account) = keyed("opencode-go", OpenAiCompatConfig::opencode_go("kimi-k3"), &fixtures);
    let mut ctx = hello();
    ctx.account = account;
    ctx.session = SessionId::new("");
    ok(collect(&brain, ctx).await);
    let sent = fixtures.sent();
    assert!(sent[0].headers.iter().all(|(name, _)| name != "x-opencode-session"), "no header at all, not an empty one");
}

#[test]
fn a_model_that_is_not_for_chat_never_counts_as_able_to_act() {
    let models = super::parse_models(&json!({ "data": [
        { "id": "embedder", "type": "embedding" },
        { "id": "decider", "type": "decision", "capabilities": { "tools": { "supported": true } } },
        { "id": "chatty", "type": "chat" },
    ]}));
    assert_eq!(
        models.iter().map(|m| (m.id.as_str(), m.supports_tools)).collect::<Vec<_>>(),
        [("embedder", Some(false)), ("decider", Some(false)), ("chatty", None)]
    );
}

#[test]
fn an_opencode_model_training_on_requests_never_counts_as_able_to_act_and_the_free_tier_is_marked_free() {
    let tools = json!({ "tools": { "supported": true } });
    let plan = json!({ "go": 15 });
    let models = super::parse_models(&json!({ "data": [
        { "id": "planned", "type": "chat", "capabilities": tools, "go": { "monthly_usage": plan, "training": false } },
        { "id": "free-tier", "type": "chat", "capabilities": tools, "go": { "monthly_usage": null, "training": false } },
        { "id": "trains", "type": "chat", "capabilities": tools, "go": { "monthly_usage": plan, "training": true } },
        { "id": "not-opencode", "capabilities": tools },
    ]}));
    assert_eq!(
        models.iter().map(|m| (m.id.as_str(), m.supports_tools, m.free)).collect::<Vec<_>>(),
        [
            ("planned", Some(true), None),
            ("free-tier", Some(true), Some(true)),
            ("trains", Some(false), None),
            ("not-opencode", Some(true), None)
        ]
    );
}

// ---------------------------------------------------------------------------------------------
// Local-model profiles (#13, D-109 to D-111)
// ---------------------------------------------------------------------------------------------

fn json_canned(status: u16, value: Value) -> Result<Canned, String> {
    Ok(Canned { retry_after: None, status, body: serde_json::to_vec(&value).unwrap() })
}

fn lm_studio(loaded: Option<u64>) -> Result<Canned, String> {
    let mut model = json!({ "id": "openai/gpt-oss-20b", "object": "model", "max_context_length": 131_072 });
    if let Some(n) = loaded {
        model["loaded_context_length"] = json!(n);
    }
    json_canned(200, model)
}

fn profiled(fixtures: &Arc<Fixtures>, profile: crate::Profile) -> OpenAiCompatBrain {
    OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::Local { base_url: format!("{LOCAL_URL}/") })),
        OpenAiCompatConfig::local("openai/gpt-oss-20b", profile),
        fixtures.clone(),
    )
}

/// Two long exchanges (about 5k tokens each), then a short question.
fn long_history() -> Context {
    let long = "x".repeat(20_000);
    context(vec![
        Message::text(Role::User, &long, Timestamp(0)),
        Message::text(Role::Agent, "ok", Timestamp(0)),
        Message::text(Role::User, &long, Timestamp(0)),
        Message::text(Role::Agent, "ok", Timestamp(0)),
        Message::text(Role::User, "and now?", Timestamp(0)),
    ])
}

fn small_output() -> crate::Profile {
    crate::Profile { max_output_tokens: Some(1_024), ..crate::Profile::default() }
}

/// Ollama unloads an idle model after five minutes and LM Studio after a JIT model's TTL, so a
/// model not loaded is common. Its size is the profile's when the user set one, never guessed.
#[tokio::test]
async fn a_model_not_loaded_runs_at_the_profiles_window_or_says_it_isnt_loaded() {
    let set = crate::Profile { context_window: Some(32_768), max_output_tokens: Some(8_192), ..Default::default() };
    let fixtures = Fixtures::with(vec![lm_studio(None), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, set), long_history()).await);
    let body = fixtures.sent()[1].body.clone().unwrap();
    assert_eq!(body["max_tokens"], 8_192, "half of 32k: the preset's answer fits");
    assert_eq!(body["messages"].to_string().matches(&"x".repeat(20_000)).count(), 2, "sized to 32k, not 4k");

    let fixtures = Fixtures::with(vec![lm_studio(None)]);
    let Err(BrainError::Provider(why)) = profiled(&fixtures, small_output()).think(hello()).await else {
        panic!("a model not loaded, with no window set, isn't sized by a guess")
    };
    assert!(why.contains("isn't loaded") && why.contains("/connect, then e"), "{why}");
    assert_eq!(fixtures.sent().len(), 1, "no chat request");
}

#[tokio::test]
async fn a_local_model_is_trimmed_to_the_context_it_is_loaded_with() {
    // Loaded at 8k: the two long exchanges don't fit and go.
    let fixtures = Fixtures::with(vec![lm_studio(Some(8_192)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, small_output()), long_history()).await);
    let sent = fixtures.sent();
    assert_eq!(sent[0].url, "http://localhost:1234/api/v0/models/openai/gpt-oss-20b", "asked before the step");
    let messages = sent[1].body.as_ref().unwrap()["messages"].to_string();
    assert!(messages.contains("trimmed") && !messages.contains(&"x".repeat(20_000)), "trimmed to 8k");

    // Loaded at 128k: everything fits.
    let fixtures = Fixtures::with(vec![lm_studio(Some(131_072)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, small_output()), long_history()).await);
    let messages = fixtures.sent()[1].body.as_ref().unwrap()["messages"].to_string();
    assert_eq!(messages.matches(&"x".repeat(20_000)).count(), 2, "nothing trimmed");

    // The profile caps what the server has loaded.
    let capped = crate::Profile { context_window: Some(8_192), ..small_output() };
    let fixtures = Fixtures::with(vec![lm_studio(Some(131_072)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, capped), long_history()).await);
    assert!(!fixtures.sent()[1].body.as_ref().unwrap()["messages"].to_string().contains(&"x".repeat(20_000)));
}

/// A model loaded with 4M tokens of context must not be treated as a small one.
#[tokio::test]
async fn a_model_loaded_with_millions_of_tokens_keeps_a_long_history() {
    let fixtures = Fixtures::with(vec![lm_studio(Some(4_194_304)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, small_output()), long_history()).await);
    let messages = fixtures.sent()[1].body.as_ref().unwrap()["messages"].to_string();
    assert_eq!(messages.matches(&"x".repeat(20_000)).count(), 2, "nothing trimmed at 4M");
}

/// One long turn (many steps, no new user message) is trimmed inside itself, since dropping old
/// exchanges can't shrink it.
#[tokio::test]
async fn one_long_turn_is_trimmed_inside_itself_not_refused() {
    let profile =
        crate::Profile { context_window: Some(8_192), max_output_tokens: Some(1_024), ..crate::Profile::default() };
    let fixtures = Fixtures::with(vec![lm_studio(Some(4_194_304)), fixture("text.sse")]);
    let at = Timestamp(0);
    let mut messages = vec![Message::text(Role::User, "go", at)];
    for i in 0..12 {
        let id = format!("call_{i}");
        let request = ActionRequest { id: ActionId::new(&id), action: exec("ls"), reason: None };
        let observation = breacher_contracts::Observation::new(
            ActionId::new(&id),
            breacher_contracts::Outcome::Text { content: "x".repeat(3_000) },
        );
        messages.push(Message { role: Role::Agent, content: Content::Action { request }, at });
        messages.push(Message { role: Role::Observation, content: Content::Observation { observation }, at });
    }
    ok(collect(&profiled(&fixtures, profile), context(messages)).await);
    let all = fixtures.sent()[1].body.as_ref().unwrap()["messages"].to_string();
    assert!(all.contains("trimmed to fit"), "the oldest steps go");
    assert!(all.contains("call_11"), "the newest step stays");
    assert!(!all.contains("call_0\""), "the oldest step went");
}

/// When even the newest message can't fit, the error says the window and what to do.
#[tokio::test]
async fn a_message_too_large_for_the_window_says_which_window() {
    let fixtures = Fixtures::with(vec![lm_studio(Some(8_192))]);
    let messages = vec![Message::text(Role::User, "x".repeat(100_000), Timestamp(0))];
    let err = profiled(&fixtures, small_output()).think(context(messages)).await.err().expect("refused");
    let text = err.to_string();
    assert!(text.contains("8192") && text.contains("raise"), "{text}");
}

#[tokio::test]
async fn ollama_says_through_api_ps_and_a_context_too_small_for_breacher_is_said() {
    // Not LM Studio (404), Ollama: loaded at 8k.
    let ps = json!({ "models": [{ "name": "openai/gpt-oss-20b", "context_length": 8_192 }] });
    let fixtures = Fixtures::with(vec![json_canned(404, json!({})), json_canned(200, ps), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, small_output()), long_history()).await);
    let sent = fixtures.sent();
    assert_eq!(sent[1].url, "http://localhost:1234/api/ps");
    assert!(!sent[2].body.as_ref().unwrap()["messages"].to_string().contains(&"x".repeat(20_000)));

    // A preset's 8k of output on a model loaded at 8k: halved, so the conversation still fits.
    let big_output = crate::Profile { max_output_tokens: Some(8_192), ..crate::Profile::default() };
    let fixtures = Fixtures::with(vec![lm_studio(Some(8_192)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, big_output), hello()).await);
    assert_eq!(fixtures.sent()[1].body.as_ref().unwrap()["max_tokens"], 4_096);

    // Loaded at 1k: not even the instructions and tools fit, and the user is told what to do.
    let fixtures = Fixtures::with(vec![lm_studio(Some(1_024))]);
    let err = profiled(&fixtures, small_output()).think(hello()).await.err().expect("refused");
    assert!(
        err.to_string().contains("context (1024 tokens) has no room")
            && err.to_string().contains("OLLAMA_CONTEXT_LENGTH"),
        "{err}"
    );
    assert_eq!(fixtures.sent().len(), 1, "nothing sent to the model");
}

/// A server that never answers LM Studio's path: Ollama's own server, say, behind a proxy.
struct HangsOnLmStudio(Arc<Fixtures>);

#[async_trait]
impl Transport for HangsOnLmStudio {
    async fn send(&self, request: Request) -> Result<Response, String> {
        if request.url.contains("/api/v0/") {
            std::future::pending::<()>().await;
        }
        self.0.send(request).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_hangs_on_a_probe_doesnt_hold_up_the_step_and_the_one_that_answered_is_asked_first() {
    let ps = json!({ "models": [{ "name": "openai/gpt-oss-20b", "context_length": 8_192 }] });
    let fixtures = Fixtures::with(vec![
        json_canned(200, ps.clone()),
        fixture("text.sse"),
        json_canned(200, ps),
        fixture("text.sse"),
    ]);
    let brain = OpenAiCompatBrain::with_transport(
        Arc::new(OneAccount(local(), Credential::Local { base_url: format!("{LOCAL_URL}/") })),
        OpenAiCompatConfig::local("openai/gpt-oss-20b", small_output()),
        Arc::new(HangsOnLmStudio(fixtures.clone())),
    );
    let started = tokio::time::Instant::now();
    ok(collect(&brain, hello()).await);
    let waited = started.elapsed();
    assert!(waited >= super::PROBE_TIMEOUT && waited < super::PROBE_TIMEOUT * 2, "{waited:?}");
    let started = tokio::time::Instant::now();
    ok(collect(&brain, hello()).await);
    assert!(started.elapsed() < super::PROBE_TIMEOUT, "Ollama, which answered, is asked first");
    let urls: Vec<String> = fixtures.sent().into_iter().map(|s| s.url).collect();
    assert_eq!(urls[0], "http://localhost:1234/api/ps");
    assert_eq!(urls[2], "http://localhost:1234/api/ps", "{urls:?}");
}

#[tokio::test]
async fn the_profile_reaches_the_request() {
    let profile = crate::Profile {
        temperature: Some(0.6),
        top_p: Some(0.9),
        reasoning_effort: Some("high".into()),
        parallel_tool_calls: Some(false),
        extra_instructions: Some("Answer in French.".into()),
        ..small_output()
    };
    let fixtures = Fixtures::with(vec![lm_studio(Some(32_768)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, profile), hello()).await);
    let body = fixtures.sent()[1].body.clone().unwrap();
    assert_eq!((body["temperature"].clone(), body["top_p"].clone()), (json!(0.6), json!(0.9)));
    assert_eq!((body["reasoning_effort"].clone(), body["parallel_tool_calls"].clone()), (json!("high"), json!(false)));
    assert_eq!(body["max_tokens"], 1_024);
    assert!(body["messages"][0]["content"].as_str().unwrap().ends_with("Answer in French."));
    // An empty profile adds nothing.
    let fixtures = Fixtures::with(vec![lm_studio(Some(32_768)), fixture("text.sse")]);
    ok(collect(&profiled(&fixtures, crate::Profile::default()), hello()).await);
    let body = fixtures.sent()[1].body.clone().unwrap();
    for key in ["temperature", "top_p", "reasoning_effort", "parallel_tool_calls"] {
        assert!(body.get(key).is_none(), "{key}");
    }
}

/// A stream whose answer is `text`.
fn answer(text: &str) -> Result<Canned, String> {
    let chunk = json!({ "choices": [{ "index": 0, "delta": { "content": text } }] });
    let end = json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 50, "completion_tokens": 20 } });
    Ok(Canned {
        retry_after: None,
        status: 200,
        body: format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n").into_bytes(),
    })
}

#[tokio::test]
async fn a_prompted_model_gets_its_tools_in_words_and_its_json_block_is_the_call() {
    let prompted = crate::Profile { tool_mode: crate::ToolMode::Prompted, ..small_output() };
    let reply = "Let me look.\n\n```json\n{\"tool\": \"read_file\", \"arguments\": {\"path\": \"a.rs\"}}\n```";
    let fixtures = Fixtures::with(vec![lm_studio(Some(32_768)), answer(reply)]);
    let events = ok(collect(&profiled(&fixtures, prompted.clone()), hello()).await);
    let body = fixtures.sent()[1].body.clone().unwrap();
    assert!(body.get("tools").is_none(), "no native tools");
    assert!(body["messages"][0]["content"].as_str().unwrap().contains("- `read_file`:"), "described in words");
    let said = intents(&events);
    assert_eq!(said[0], Intent::Say { text: "Let me look.".into() });
    let Intent::Act { request } = &said[1] else { panic!("{said:?}") };
    assert_eq!(
        request.action,
        breacher_contracts::Action::Sandbox {
            action: breacher_contracts::SandboxAction::ReadFile { path: "a.rs".into() }
        }
    );
    assert!(request.id.as_str().starts_with("prompted-"));
    assert_eq!(said.len(), 2, "a call, so not done");

    // Without a block, it is the answer.
    let fixtures = Fixtures::with(vec![lm_studio(Some(32_768)), answer("All done.")]);
    let events = ok(collect(&profiled(&fixtures, prompted), hello()).await);
    assert_eq!(intents(&events), [Intent::Say { text: "All done.".into() }, Intent::Done { summary: "done".into() }]);
}

/// A block that names a tool but isn't valid JSON goes back to the model to write again; the
/// turn goes on (D-107, D-111).
#[tokio::test]
async fn a_prompted_call_written_wrong_goes_back_to_the_model() {
    let prompted = crate::Profile { tool_mode: crate::ToolMode::Prompted, ..small_output() };
    let reply = "Reading.\n```json\n{\"tool\": \"read_file\", \"arguments\": {\"path\": \"a.rs\"}\n```";
    let fixtures = Fixtures::with(vec![lm_studio(Some(32_768)), answer(reply)]);
    let events = ok(collect(&profiled(&fixtures, prompted), hello()).await);
    let said = intents(&events);
    assert_eq!(said[0], Intent::Say { text: "Reading.".into() });
    let Intent::Act { request } = &said[1] else { panic!("{said:?}") };
    let breacher_contracts::Action::Unavailable { tool, why, .. } = &request.action else { panic!("{request:?}") };
    assert_eq!(tool, "read_file");
    assert!(why.contains("isn't valid JSON") && why.contains("Write it again"), "{why}");
    assert_eq!(said.len(), 2, "not done: the model gets it back");
}

/// Servers name their readable reasoning differently, and some send it only encrypted (D-204;
/// OpenCode Go, seen live 2026-12-23).
#[tokio::test]
async fn readable_reasoning_is_found_wherever_the_server_puts_it() {
    let deltas = [
        json!({ "reasoning": "a" }),
        json!({ "reasoning": "", "reasoning_content": "b" }),
        json!({ "reasoning_details": [{ "type": "reasoning.summary", "summary": "c" }] }),
        json!({ "reasoning": "d", "reasoning_details": [{ "type": "reasoning.text", "text": "d" }] }),
        json!({ "reasoning_details": [{ "type": "reasoning.encrypted", "data": "SECRET" }] }),
        json!({ "content": "hi" }),
    ];
    let mut body: String =
        deltas.iter().map(|d| format!("data: {}\n\n", json!({ "choices": [{ "index": 0, "delta": d }] }))).collect();
    let end = json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] });
    body.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
    let fixtures = Fixtures::with(vec![Ok(Canned { retry_after: None, status: 200, body: body.into_bytes() })]);
    let (brain, account) = keyed("opencode-go", OpenAiCompatConfig::opencode_go("kimi-k3"), &fixtures);
    let mut context = hello();
    context.account = account;
    let shown: Vec<String> = collect(&brain, context)
        .await
        .into_iter()
        .filter_map(|event| match event {
            Ok(BrainEvent::ReasoningDelta { text }) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(shown, ["a", "b", "c", "d"]);
}

/// gpt-oss writes its calls in a format of its own; with no tools declared, LM Studio drops them
/// and streams only the reasoning (seen live, 2026-12-04). That is said, never "done".
#[tokio::test]
async fn a_prompted_answer_with_nothing_in_it_is_said_never_done() {
    let prompted = crate::Profile { tool_mode: crate::ToolMode::Prompted, ..small_output() };
    let thought = json!({ "choices": [{ "index": 0, "delta": { "reasoning": "Use read_file." } }] });
    let end = json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 50, "completion_tokens": 20 } });
    let body = format!("data: {thought}\n\ndata: {end}\n\ndata: [DONE]\n\n").into_bytes();
    let fixtures = Fixtures::with(vec![lm_studio(Some(32_768)), Ok(Canned { retry_after: None, status: 200, body })]);
    let events = collect(&profiled(&fixtures, prompted), hello()).await;
    let Some(Err(BrainError::Provider(why))) = events.last() else { panic!("{events:?}") };
    assert!(why.contains("no JSON tool call") && why.contains("native"), "{why}");
    assert!(
        events.contains(&Ok(BrainEvent::ReasoningDelta { text: "Use read_file.".into() })),
        "the reasoning is shown as it streams: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, Ok(BrainEvent::Usage { .. }))), "its usage is still counted");
    assert!(!events.iter().any(|e| matches!(e, Ok(BrainEvent::Intent { intent: Intent::Done { .. } }))));
}

// ---------------------------------------------------------------------------------------------
// Rate limits
// ---------------------------------------------------------------------------------------------

/// OpenRouter's answer for a free model its upstream provider is limiting (the shape it sends).
const UPSTREAM_LIMITED: &str = r#"{"error":{"message":"Provider returned error","code":429,"metadata":{"raw":"qwen/qwen3-coder:free is temporarily rate-limited upstream. Please retry shortly.","provider_name":"Chutes"}}}"#;

#[tokio::test(start_paused = true)]
async fn a_rate_limit_that_clears_is_waited_out_and_the_step_goes_on() {
    let limited = || Ok(Canned { retry_after: None, status: 429, body: UPSTREAM_LIMITED.as_bytes().to_vec() });
    let fixtures = Fixtures::with(vec![limited(), limited(), fixture("openrouter_text.sse")]);
    let items = collect(&openrouter_brain(&fixtures), openrouter_context()).await;
    assert!(items.iter().all(Result::is_ok), "{items:?}");
    assert_eq!(fixtures.sent().len(), 3, "two retries, then the answer");
}

#[tokio::test(start_paused = true)]
async fn a_rate_limit_that_lasts_fails_with_the_upstream_reason_after_a_few_tries() {
    let limited = || Ok(Canned { retry_after: None, status: 429, body: UPSTREAM_LIMITED.as_bytes().to_vec() });
    let fixtures = Fixtures::with((0..4).map(|_| limited()).collect());
    let Err(err) = openrouter_brain(&fixtures).think(openrouter_context()).await else { panic!("limited") };
    let text = err.to_string();
    assert!(text.contains("temporarily rate-limited upstream") && text.contains("tried 4 times"), "{text}");
    assert_eq!(fixtures.sent().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_used_up_daily_quota_is_not_retried() {
    let body = br#"{"error":{"message":"Rate limit exceeded: free-models-per-day. Add 10 credits to unlock 1000 free model requests per day","code":429}}"#;
    let fixtures = Fixtures::with(vec![Ok(Canned { retry_after: None, status: 429, body: body.to_vec() })]);
    let Err(err) = openrouter_brain(&fixtures).think(openrouter_context()).await else { panic!("limited") };
    assert!(err.to_string().contains("free-models-per-day"), "{err}");
    assert_eq!(fixtures.sent().len(), 1, "waiting won't bring the quota back");
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_past_the_cap_fails_at_once_without_waiting() {
    let fixtures = Fixtures::with(vec![Ok(Canned { retry_after: Some("60".into()), status: 429, body: b"".to_vec() })]);
    let Err(err) = openrouter_brain(&fixtures).think(openrouter_context()).await else { panic!("limited") };
    assert!(matches!(err, BrainError::RateLimited { retry_after_ms: Some(60_000) }), "{err}");
    assert_eq!(fixtures.sent().len(), 1, "a minute is too long to keep the step silent");
}

/// OpenAI, Groq and Mistral send a 429 with a plain message: it stays RateLimited (with the
/// header's wait) and is retried like any other.
#[tokio::test(start_paused = true)]
async fn a_plain_429_from_another_provider_is_still_retried_as_rate_limited() {
    let body = br#"{"error":{"message":"Rate limit reached for llama-3.3-70b on requests per min (RPM): Limit 30"}}"#;
    let fixtures =
        Fixtures::with(vec![Ok(Canned { retry_after: None, status: 429, body: body.to_vec() }), fixture("text.sse")]);
    let (brain, account) = keyed("groq", OpenAiCompatConfig::groq("llama-3.3-70b"), &fixtures);
    let mut ctx = hello();
    ctx.account = account;
    let items = collect(&brain, ctx).await;
    assert!(items.iter().all(Result::is_ok), "{items:?}");
    assert_eq!(fixtures.sent().len(), 2, "the generic 429 was retried");
}
