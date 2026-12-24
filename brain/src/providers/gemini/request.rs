//! [`Context`](breacher_contracts::Context) → Gemini `generateContent` `contents` (D-099).
//!
//! * roles are `user` and `model`; the system prompt is `systemInstruction`;
//! * the agent's text and tool calls of one step become one `model` content: text parts, then
//!   `functionCall` parts (`args` as an object, the call's `id`);
//! * every observation becomes a `functionResponse` part (the call's `id` and `name`) in the
//!   `user` content right after, all of one step's results together, in call order; a missing one
//!   is filled in, an orphan dropped;
//! * consecutive `user` contents merge (results, then notes and text);
//! * **thought signatures** (recorded as `Content::Reasoning { provider: "gemini" }`) go back on
//!   the very part they came with: a call's on that call, a text's on that text. Gemini 3 and
//!   later refuse a step whose first `functionCall` has none, so a step without one (history from
//!   another provider, or from before signatures) gets Google's documented placeholder;
//! * Breacher's notices are bracketed user text; other providers' reasoning is skipped.

use std::collections::HashMap;

use breacher_contracts::{Content, Message, Role};
use serde_json::{Value, json};

use crate::providers::common::history::{TRIMMED_NOTE, observation_text, plan_text};
use crate::providers::common::ids::wire;
use crate::providers::common::tools::tool_use_for;

/// What Google documents for a call that has no signature of its own
/// (aistudio.google.com/docs/thought-signatures, read 2026-12-02).
pub(crate) const NO_SIGNATURE: &str = "skip_thought_signature_validator";

/// A tool definition `{name, description, input_schema}` as a Gemini function declaration. The
/// schema is real JSON Schema, so it goes in `parametersJsonSchema` (not the OpenAPI subset of
/// `parameters`, which has no `anyOf` on every model and no `additionalProperties`).
pub(crate) fn declaration(definition: &Value) -> Value {
    json!({
        "name": definition["name"],
        "description": definition["description"],
        "parametersJsonSchema": definition["input_schema"],
    })
}

enum Turn {
    User(Vec<Value>),
    Model { parts: Vec<Value>, calls: Vec<(String, String)> },
    Result { id: String, part: Value },
}

/// The `contents` array for a conversation; `own` names whose reasoning goes back (`gemini`, or
/// `vertex` through Vertex AI).
pub(crate) fn contents(conversation: &[Message], trimmed: bool, own: &str) -> Vec<Value> {
    let mut turns: Vec<Turn> = Vec::new();
    if trimmed {
        user(&mut turns, text(TRIMMED_NOTE));
    }
    // Signatures recorded for calls (by id), and one waiting for the next text.
    let mut call_signatures: HashMap<String, String> = HashMap::new();
    for message in conversation {
        if let Content::Reasoning { provider, data } = &message.content {
            if provider.as_str() == own {
                if let (Some(call), Some(signature)) = (data["call"].as_str(), data["signature"].as_str()) {
                    call_signatures.insert(call.to_string(), signature.to_string());
                }
            }
        }
    }
    let mut text_signature: Option<String> = None;
    // Names of the calls made, for their results.
    let mut names: HashMap<String, String> = HashMap::new();
    for message in conversation {
        match (&message.role, &message.content) {
            (_, Content::Text { text: body }) if body.is_empty() => {}
            (Role::Agent, Content::Text { text: body }) => {
                let mut part = text(body);
                if let Some(signature) = text_signature.take() {
                    part["thoughtSignature"] = json!(signature);
                }
                model(&mut turns).0.push(part);
            }
            (Role::System, Content::Text { text: body }) => {
                user(&mut turns, text(&format!("[Note from Breacher: {body}]")))
            }
            (_, Content::Text { text: body }) => user(&mut turns, text(body)),
            (_, Content::Action { request }) => {
                let (name, args) = tool_use_for(&request.action);
                // Its signature is recorded under the id Gemini gave, which always fits.
                let raw = request.id.as_str();
                let id = wire(raw).into_owned();
                let mut part = json!({ "functionCall": { "id": id, "name": name, "args": args } });
                if let Some(signature) = call_signatures.get(raw) {
                    part["thoughtSignature"] = json!(signature);
                }
                names.insert(id.clone(), name.clone());
                let (parts, calls) = model(&mut turns);
                parts.push(part);
                calls.push((id, name));
            }
            (_, Content::Observation { observation }) => {
                let id = wire(observation.action_id.as_str()).into_owned();
                let Some(name) = names.get(&id) else { continue };
                let (body, is_error) = observation_text(observation);
                let response = if is_error { json!({ "error": body }) } else { json!({ "output": body }) };
                let part = json!({ "functionResponse": { "id": id, "name": name, "response": response } });
                turns.push(Turn::Result { id, part });
            }
            (_, Content::Plan { plan }) => model(&mut turns).0.push(text(&plan_text(plan))),
            (_, Content::Reasoning { provider, data }) if provider.as_str() == own => {
                if data["text"].as_bool() == Some(true) {
                    text_signature = data["signature"].as_str().map(str::to_string);
                }
            }
            // Never part of the model's message (D-029); other providers' reasoning is theirs.
            (_, Content::Reasoning { .. } | Content::Summary { .. }) => {}
        }
    }
    let mut out = render(turns);
    if out.first().is_none_or(|c| c["role"] != "user") {
        out.insert(0, json!({ "role": "user", "parts": [text("[Continue.]")] }));
    }
    if out.last().is_some_and(|c| c["role"] == "model") {
        out.push(json!({ "role": "user", "parts": [text("[Continue.]")] }));
    }
    out
}

fn text(body: &str) -> Value {
    json!({ "text": body })
}

fn user(turns: &mut Vec<Turn>, part: Value) {
    match turns.last_mut() {
        Some(Turn::User(parts)) => parts.push(part),
        _ => turns.push(Turn::User(vec![part])),
    }
}

fn model(turns: &mut Vec<Turn>) -> (&mut Vec<Value>, &mut Vec<(String, String)>) {
    // A text after this step's calls starts a new step: the calls' results come between.
    if !matches!(turns.last(), Some(Turn::Model { .. })) {
        turns.push(Turn::Model { parts: Vec::new(), calls: Vec::new() });
    }
    match turns.last_mut() {
        Some(Turn::Model { parts, calls }) => (parts, calls),
        _ => unreachable!("a model turn was just pushed"),
    }
}

/// Turns into contents: each model step's calls answered in order, right after it.
fn render(turns: Vec<Turn>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    // The latest step's calls, and the results that came for them.
    let mut open: Vec<(String, String)> = Vec::new();
    let mut answers: HashMap<String, Value> = HashMap::new();
    let close = |out: &mut Vec<Value>, open: &mut Vec<(String, String)>, answers: &mut HashMap<String, Value>| {
        if open.is_empty() {
            return;
        }
        let parts: Vec<Value> = open
            .drain(..)
            .map(|(id, name)| {
                answers.remove(&id).unwrap_or_else(|| {
                    json!({ "functionResponse": { "id": id, "name": name,
                        "response": { "error": "no result was recorded for this call" } } })
                })
            })
            .collect();
        answers.clear();
        push(out, "user", parts);
    };
    for turn in turns {
        match turn {
            Turn::Result { id, part } => {
                if open.iter().any(|(open_id, _)| open_id == &id) {
                    answers.insert(id, part);
                }
            }
            Turn::User(parts) => {
                close(&mut out, &mut open, &mut answers);
                push(&mut out, "user", parts);
            }
            Turn::Model { mut parts, calls } => {
                close(&mut out, &mut open, &mut answers);
                // Gemini 3+: the first call of a step must carry a signature.
                if let Some(first) = parts.iter_mut().find(|p| !p["functionCall"].is_null()) {
                    if first["thoughtSignature"].is_null() {
                        first["thoughtSignature"] = json!(NO_SIGNATURE);
                    }
                }
                push(&mut out, "model", parts);
                open = calls;
            }
        }
    }
    close(&mut out, &mut open, &mut answers);
    out
}

/// Appends a content, merging it into the previous one of the same role (parts kept whole).
fn push(out: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut().filter(|c| c["role"] == role) {
        if let Some(existing) = last["parts"].as_array_mut() {
            existing.extend(parts);
            return;
        }
    }
    out.push(json!({ "role": role, "parts": parts }));
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        Action, ActionId, ActionRequest, Observation, Outcome, ProviderId, SandboxAction, Timestamp,
    };

    use super::*;
    use crate::providers::gemini::PROVIDER;

    const T: Timestamp = Timestamp(0);

    fn user_msg(body: &str) -> Message {
        Message::text(Role::User, body, T)
    }

    fn agent(body: &str) -> Message {
        Message::text(Role::Agent, body, T)
    }

    fn action(id: &str, command: &str) -> Message {
        let request = ActionRequest {
            id: ActionId::new(id),
            action: Action::Sandbox {
                action: SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: false },
            },
            reason: None,
        };
        Message { role: Role::Agent, content: Content::Action { request }, at: T }
    }

    fn observation(id: &str, outcome: Outcome) -> Message {
        let observation = Observation::new(ActionId::new(id), outcome);
        Message { role: Role::Observation, content: Content::Observation { observation }, at: T }
    }

    fn signature(provider: &str, data: Value) -> Message {
        Message { role: Role::Agent, content: Content::Reasoning { provider: ProviderId::new(provider), data }, at: T }
    }

    fn ok(stdout: &str) -> Outcome {
        Outcome::Exec { exit_code: Some(0), stdout: stdout.into(), stderr: String::new() }
    }

    #[test]
    fn a_parallel_step_keeps_its_signature_on_the_first_call_and_its_results_in_order() {
        let conversation = vec![
            user_msg("go"),
            agent("Running both."),
            signature("gemini", json!({ "call": "c1", "signature": "SIG-1" })),
            action("c1", "ls"),
            action("c2", "pwd"),
            observation("c2", Outcome::Denied { reason: "no".into() }),
            observation("c1", ok("a.rs")),
            signature("gemini", json!({ "text": true, "signature": "SIG-T" })),
            agent("done here"),
            user_msg("thanks"),
        ];
        let sent = contents(&conversation, false, PROVIDER);
        assert_eq!(
            sent,
            vec![
                json!({ "role": "user", "parts": [{ "text": "go" }] }),
                json!({ "role": "model", "parts": [
                    { "text": "Running both." },
                    { "functionCall": { "id": "c1", "name": "exec", "args": { "command": "ls" } }, "thoughtSignature": "SIG-1" },
                    { "functionCall": { "id": "c2", "name": "exec", "args": { "command": "pwd" } } },
                ] }),
                json!({ "role": "user", "parts": [
                    { "functionResponse": { "id": "c1", "name": "exec", "response": { "output": "exit code: 0\n--- stdout ---\na.rs\n--- stderr ---\n" } } },
                    { "functionResponse": { "id": "c2", "name": "exec", "response": { "error": "Denied: no" } } },
                ] }),
                json!({ "role": "model", "parts": [{ "text": "done here", "thoughtSignature": "SIG-T" }] }),
                json!({ "role": "user", "parts": [{ "text": "thanks" }] }),
            ]
        );
    }

    #[test]
    fn a_step_without_a_signature_gets_the_documented_placeholder() {
        // History from another provider: its reasoning is skipped, and Gemini 3 would refuse the
        // call without a signature.
        let conversation = vec![
            user_msg("go"),
            signature("anthropic", json!({ "type": "thinking", "signature": "anthropic-only" })),
            action("toolu_1", "ls"),
            observation("toolu_1", ok("x")),
        ];
        let sent = contents(&conversation, false, PROVIDER);
        assert_eq!(sent[1]["parts"][0]["thoughtSignature"], NO_SIGNATURE);
        assert!(!serde_json::to_string(&sent).unwrap().contains("anthropic-only"), "another provider's data stays out");
        assert_eq!(sent.last().unwrap()["role"], "user", "a result may end the request");
    }

    #[test]
    fn missing_results_are_filled_in_orphans_dropped_and_notes_merge_into_user() {
        let conversation = vec![
            user_msg("go"),
            action("c1", "ls"),
            Message::text(Role::System, "interrupted by the user", T),
            observation("ghost", ok("x")),
            user_msg("never mind"),
        ];
        let sent = contents(&conversation, true, PROVIDER);
        assert_eq!(sent[0], json!({ "role": "user", "parts": [{ "text": TRIMMED_NOTE }, { "text": "go" }] }));
        assert_eq!(sent[2]["role"], "user");
        let parts = sent[2]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["functionResponse"]["response"]["error"], "no result was recorded for this call");
        assert_eq!(parts[1], json!({ "text": "[Note from Breacher: interrupted by the user]" }));
        assert_eq!(parts[2], json!({ "text": "never mind" }));
        assert_eq!(sent.len(), 3, "the orphan is dropped");
    }

    #[test]
    fn the_request_starts_and_ends_with_the_user() {
        let sent = contents(&[agent("hello")], false, PROVIDER);
        assert_eq!(sent.first().unwrap()["role"], "user");
        assert_eq!(sent.last().unwrap()["role"], "user");
        assert_eq!(
            contents(&[], false, PROVIDER),
            vec![json!({ "role": "user", "parts": [{ "text": "[Continue.]" }] })]
        );
    }

    #[test]
    fn tools_are_declared_with_their_json_schema() {
        let definition = json!({ "name": "exec", "description": "Run.", "input_schema": { "type": "object", "additionalProperties": false } });
        assert_eq!(
            declaration(&definition),
            json!({ "name": "exec", "description": "Run.", "parametersJsonSchema": { "type": "object", "additionalProperties": false } })
        );
    }
}
