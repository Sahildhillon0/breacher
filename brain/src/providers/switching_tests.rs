//! Switching provider mid-session (D-104, D-108): one history holding a step from every
//! provider is sent by each brain, and each request is one its provider takes. Only its own
//! reasoning goes back; every call keeps its result; every tool-call id fits its rules; Gemini
//! puts its placeholder on the steps it didn't sign.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use breacher_contracts::{
    AccountInfo, AccountRef, Action, ActionId, ActionRequest, Brain, Content, Context, Credential, Credentials,
    CredentialsError, Limits, Message, Observation, Outcome, Primer, ProviderId, Revocation, Role, SandboxAction,
    SandboxActionKind, Secret, SessionId, Timestamp,
};
use futures::StreamExt;
use serde_json::{Value, json};

use crate::providers::common::ids;
use crate::providers::common::replay::Replay;
use crate::{
    AnthropicBrain, AnthropicConfig, GeminiBrain, GeminiConfig, OpenAiBrain, OpenAiCompatBrain, OpenAiCompatConfig,
    OpenAiConfig,
};

/// A key for any account.
struct AnyKey;

#[async_trait]
impl Credentials for AnyKey {
    async fn list(&self, _provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        Ok(Vec::new())
    }
    async fn get(&self, _account: &AccountRef) -> Result<Credential, CredentialsError> {
        Ok(Credential::ApiKey(Secret::new("test-key-not-real")))
    }
    async fn default_account(&self, _provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        Ok(None)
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
        Err(CredentialsError::Unsupported("test".into()))
    }
}

const T: Timestamp = Timestamp(0);
/// What each provider's reasoning carries, to find it in a request.
const ANTHROPIC_SIG: &str = "SIG-ANTHROPIC-thinking";
const GEMINI_SIG: &str = "SIG-GEMINI-call";
const OPENAI_ENC: &str = "ENC-OPENAI-reasoning";
/// An id an OpenAI-compatible server sent (Kimi K2's form), which Anthropic would refuse.
const FOREIGN: &str = "functions.read_file:0";

fn reasoning(provider: &str, data: Value) -> Message {
    Message { role: Role::Agent, content: Content::Reasoning { provider: ProviderId::new(provider), data }, at: T }
}

fn call(id: &str, command: &str) -> [Message; 2] {
    let request = ActionRequest {
        id: ActionId::new(id),
        action: Action::Sandbox {
            action: SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: false },
        },
        reason: None,
    };
    let observation = Observation::new(
        ActionId::new(id),
        Outcome::Exec { exit_code: Some(0), stdout: format!("ran {command}"), stderr: String::new() },
    );
    [
        Message { role: Role::Agent, content: Content::Action { request }, at: T },
        Message { role: Role::Observation, content: Content::Observation { observation }, at: T },
    ]
}

/// A session that went Anthropic → Gemini → OpenAI → an OpenAI-compatible server.
fn history() -> Vec<Message> {
    let mut messages = vec![Message::text(Role::User, "start", T)];
    messages.push(reasoning(
        "anthropic",
        json!({ "type": "thinking", "thinking": "look first", "signature": ANTHROPIC_SIG }),
    ));
    messages.extend(call("toolu_01AnthropicCall", "ls"));
    messages.push(reasoning("gemini", json!({ "call": "gemini-19a2b-0", "signature": GEMINI_SIG })));
    messages.extend(call("gemini-19a2b-0", "pwd"));
    messages.push(reasoning(
        "openai",
        json!({ "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": OPENAI_ENC }),
    ));
    messages.extend(call("call_OpenAi123", "whoami"));
    messages.extend(call(FOREIGN, "cat a.rs"));
    messages.push(Message::text(Role::User, "and now?", T));
    messages
}

fn context(provider: &str) -> Context {
    Context {
        session: SessionId::new("s"),
        account: AccountRef::new(provider, "default"),
        model: None,
        instructions: "You are Breacher.".into(),
        primer: Primer::default(),
        messages: history(),
        sandbox_actions: SandboxActionKind::ALL.to_vec(),
        knowledge_tools: vec![],
        planning: false,
        subagents: true,
        limits: Limits::default(),
    }
}

/// The tool-call ids in a request: (calls, results), in order, whatever the provider's format.
fn tool_ids(value: &Value, calls: &mut Vec<String>, results: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
            match object.get("type").and_then(Value::as_str) {
                Some("tool_use") => calls.extend(text("id")),
                Some("tool_result") => results.extend(text("tool_use_id")),
                Some("function_call") => calls.extend(text("call_id")),
                Some("function_call_output") => results.extend(text("call_id")),
                _ => {}
            }
            if let Some(id) = object.get("functionCall").and_then(|c| c["id"].as_str()) {
                calls.push(id.to_string());
            }
            if let Some(id) = object.get("functionResponse").and_then(|r| r["id"].as_str()) {
                results.push(id.to_string());
            }
            if let Some(Value::Array(tool_calls)) = object.get("tool_calls") {
                calls.extend(tool_calls.iter().filter_map(|c| c["id"].as_str().map(str::to_string)));
            }
            if object.get("role").and_then(Value::as_str) == Some("tool") {
                results.extend(text("tool_call_id"));
            }
            for (key, inner) in object {
                if key != "functionCall" && key != "functionResponse" && key != "tool_calls" {
                    tool_ids(inner, calls, results);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| tool_ids(item, calls, results)),
        _ => {}
    }
}

/// What each brain sent for the mixed history, after answering from `fixture`.
async fn sent(brain: &dyn Brain, replay: &Replay, provider: &str) -> Value {
    let stream = brain.think(context(provider)).await.unwrap_or_else(|err| panic!("{provider}: {err}"));
    let _: Vec<_> = stream.collect().await;
    replay.request_bodies().pop().expect("a request")
}

#[tokio::test]
async fn every_provider_gets_a_request_it_takes_from_a_history_of_all_of_them() {
    let credentials: Arc<dyn Credentials> = Arc::new(AnyKey);
    let replay = Replay::new();
    replay
        .push_fixture("anthropic/fixtures/text.sse")
        .push_fixture("gemini/fixtures/text.sse")
        .push_fixture("openai/fixtures/text.sse")
        .push_fixture("openai_compat/fixtures/text.sse")
        .push_fixture("openai_compat/fixtures/text.sse");
    let anthropic = AnthropicBrain::replaying(credentials.clone(), AnthropicConfig::default(), &replay);
    let gemini = GeminiBrain::replaying(credentials.clone(), GeminiConfig::new("gemini-3.8-flash"), &replay);
    let openai = OpenAiBrain::replaying(credentials.clone(), OpenAiConfig::new("gpt-5.4"), &replay);
    let mistral =
        OpenAiCompatBrain::replaying(credentials.clone(), OpenAiCompatConfig::mistral("mistral-large-latest"), &replay);
    let custom = OpenAiCompatBrain::replaying(
        credentials.clone(),
        OpenAiCompatConfig::custom("https://llm.example.com/v1", "m"),
        &replay,
    );
    let targets: [(&dyn Brain, &str, &str); 5] = [
        (&anthropic, "anthropic", ANTHROPIC_SIG),
        (&gemini, "gemini", GEMINI_SIG),
        (&openai, "openai", OPENAI_ENC),
        (&mistral, "mistral", ""),
        (&custom, "custom", ""),
    ];
    for (brain, provider, own) in targets {
        let body = sent(brain, &replay, provider).await;
        let text = body.to_string();

        // Only its own reasoning goes back.
        for marker in [ANTHROPIC_SIG, GEMINI_SIG, OPENAI_ENC] {
            let expected = marker == own;
            assert_eq!(text.contains(marker), expected, "{provider}: {marker} sent = {}: {text}", !expected);
        }

        // Every call keeps its result, and every id fits the provider's rules.
        let (mut calls, mut results) = (Vec::new(), Vec::new());
        tool_ids(&body, &mut calls, &mut results);
        assert_eq!(calls.len(), 4, "{provider}: {calls:?}");
        let (called, answered): (BTreeSet<_>, BTreeSet<_>) = (calls.iter().collect(), results.iter().collect());
        assert_eq!(called, answered, "{provider}: every call keeps its result");
        assert_eq!(called.len(), 4, "{provider}: four distinct calls");
        for id in &calls {
            let fits = if provider == "mistral" {
                id.len() == 9 && id.chars().all(|c| c.is_ascii_alphanumeric())
            } else {
                ids::fits(id)
            };
            assert!(fits, "{provider}: the id {id:?} breaks its rules");
        }
        assert!(!text.contains(FOREIGN), "{provider}: the foreign id went out as it was");
    }

    // Gemini: its own call keeps its signature; each step it didn't sign gets the placeholder.
    let gemini_body = replay.request_bodies()[1].clone();
    let steps: Vec<&Value> = gemini_body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["role"] == "model" && c["parts"].as_array().unwrap().iter().any(|p| !p["functionCall"].is_null()))
        .collect();
    assert_eq!(steps.len(), 4, "{gemini_body}");
    for step in steps {
        let first = step["parts"].as_array().unwrap().iter().find(|p| !p["functionCall"].is_null()).unwrap();
        let expected = if first["functionCall"]["id"] == "gemini-19a2b-0" {
            GEMINI_SIG
        } else {
            "skip_thought_signature_validator"
        };
        assert_eq!(first["thoughtSignature"], expected, "{step}");
    }
}
