//! [`Context`](breacher_contracts::Context) → Responses API `input` items (D-100).
//!
//! * the system prompt is `instructions`;
//! * user text is a `user` message, the agent's text an `assistant` message;
//! * each tool call is a `function_call` item (`call_id`, `name`, `arguments` as a JSON string),
//!   and each observation a `function_call_output` after the step that called it, whatever else
//!   the step said (a missing one is filled in, an orphan dropped);
//! * OpenAI's reasoning items, recorded as `Content::Reasoning { provider: "openai" }`, go back
//!   as they came (with `store: false` they carry `encrypted_content`), in the same place: the
//!   function-calling guide requires the reasoning items returned with tool calls to be passed
//!   back with the calls' outputs;
//! * Breacher's notices are bracketed user text; other providers' reasoning is skipped.

use std::collections::HashSet;

use breacher_contracts::{Content, Message, Role};
use serde_json::{Value, json};

use crate::providers::common::history::{TRIMMED_NOTE, observation_text, plan_text};
use crate::providers::common::ids::wire;
use crate::providers::common::tools::tool_use_for;

/// A tool definition `{name, description, input_schema}` as a Responses function tool. Not
/// strict: strict mode needs every property required and no open objects, which knowledge tools'
/// schemas don't promise.
pub(crate) fn function_tool(definition: &Value) -> Value {
    json!({
        "type": "function",
        "name": definition["name"],
        "description": definition["description"],
        "parameters": definition["input_schema"],
        "strict": false,
    })
}

/// The `input` items for a conversation; `own` names whose reasoning goes back (`openai`, or
/// `azure` through Azure).
pub(crate) fn input(conversation: &[Message], trimmed: bool, own: &str) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    if trimmed {
        items.push(user(TRIMMED_NOTE));
    }
    // The latest step's calls still waiting for an output, and every call made.
    let mut open: Vec<String> = Vec::new();
    let mut called: HashSet<String> = HashSet::new();
    let close = |items: &mut Vec<Value>, open: &mut Vec<String>| {
        for id in open.drain(..) {
            items.push(json!({ "type": "function_call_output", "call_id": id, "output": "Error: no result was recorded for this call." }));
        }
    };
    // Something the agent made. After the previous step's outputs it starts a new step; before
    // them it is one step's text, plan or reasoning beside its calls, whose outputs still come.
    let agent = |items: &mut Vec<Value>, open: &mut Vec<String>, item: Value| {
        if items.last().is_some_and(|i| i["type"] == "function_call_output") {
            close(items, open);
        }
        items.push(item);
    };
    for message in conversation {
        match (&message.role, &message.content) {
            (_, Content::Text { text }) if text.is_empty() => {}
            (Role::Agent, Content::Text { text }) => {
                agent(&mut items, &mut open, json!({ "role": "assistant", "content": text }));
            }
            (Role::System, Content::Text { text }) => {
                close(&mut items, &mut open);
                items.push(user(&format!("[Note from Breacher: {text}]")));
            }
            (_, Content::Text { text }) => {
                close(&mut items, &mut open);
                items.push(user(text));
            }
            (_, Content::Action { request }) => {
                let (name, input) = tool_use_for(&request.action);
                let id = wire(request.id.as_str()).into_owned();
                let call =
                    json!({ "type": "function_call", "call_id": id, "name": name, "arguments": input.to_string() });
                agent(&mut items, &mut open, call);
                called.insert(id.clone());
                open.push(id);
            }
            (_, Content::Observation { observation }) => {
                let id = wire(observation.action_id.as_str());
                let id = id.as_ref();
                if !open.iter().any(|o| o == id) {
                    continue; // An orphan, or answered already.
                }
                open.retain(|o| o != id);
                let (text, is_error) = observation_text(observation);
                let output = if is_error { format!("Error: {text}") } else { text };
                items.push(json!({ "type": "function_call_output", "call_id": id, "output": output }));
            }
            (_, Content::Plan { plan }) => {
                agent(&mut items, &mut open, json!({ "role": "assistant", "content": plan_text(plan) }));
            }
            (_, Content::Reasoning { provider, data }) if provider.as_str() == own => {
                let mut item = data.clone();
                // Output-only fields the input doesn't take.
                if let Some(object) = item.as_object_mut() {
                    object.remove("status");
                }
                agent(&mut items, &mut open, item);
            }
            // Never part of the model's message (D-029); other providers' reasoning is theirs.
            (_, Content::Reasoning { .. } | Content::Summary { .. }) => {}
        }
    }
    close(&mut items, &mut open);
    // A reasoning item must be followed by what it led to (a call, or the reply); one that
    // isn't (a step cut off before, or history from before this rule) is left out, or the API
    // rejects this request and every later one.
    let keep: Vec<bool> = (0..items.len())
        .map(|i| {
            items[i]["type"] != "reasoning"
                || items.get(i + 1).is_some_and(|next| next["type"] == "function_call" || next["role"] == "assistant")
        })
        .collect();
    let mut keep = keep.into_iter();
    items.retain(|_| keep.next().unwrap_or(true));
    if items.is_empty() || items.last().is_some_and(|i| i["role"] == "assistant") {
        items.push(user("[Continue.]"));
    }
    items
}

fn user(text: &str) -> Value {
    json!({ "role": "user", "content": text })
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        Action, ActionId, ActionRequest, Observation, Outcome, ProviderId, SandboxAction, Timestamp,
    };

    use super::*;
    use crate::providers::openai::PROVIDER;

    const T: Timestamp = Timestamp(0);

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

    fn observation(id: &str, stdout: &str) -> Message {
        let observation = Observation::new(
            ActionId::new(id),
            Outcome::Exec { exit_code: Some(0), stdout: stdout.into(), stderr: String::new() },
        );
        Message { role: Role::Observation, content: Content::Observation { observation }, at: T }
    }

    fn reasoning(provider: &str, data: Value) -> Message {
        Message { role: Role::Agent, content: Content::Reasoning { provider: ProviderId::new(provider), data }, at: T }
    }

    #[test]
    fn reasoning_items_go_back_in_place_with_the_calls_and_their_outputs() {
        let item = json!({ "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAA…", "status": "completed" });
        let conversation = vec![
            Message::text(Role::User, "go", T),
            reasoning("openai", item),
            action("call_1", "ls"),
            action("call_2", "pwd"),
            observation("call_2", "/w"),
            observation("call_1", "a.rs"),
            Message::text(Role::Agent, "done", T),
        ];
        let sent = input(&conversation, false, PROVIDER);
        let kinds: Vec<String> =
            sent.iter().map(|i| i["type"].as_str().or(i["role"].as_str()).unwrap_or_default().to_string()).collect();
        assert_eq!(
            kinds,
            [
                "user",
                "reasoning",
                "function_call",
                "function_call",
                "function_call_output",
                "function_call_output",
                "assistant",
                "user"
            ]
        );
        assert_eq!(sent[1], json!({ "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAA…" }));
        assert_eq!(sent[2]["arguments"], json!({ "command": "ls" }).to_string());
        assert_eq!(sent[4]["call_id"], "call_2");
    }

    #[test]
    fn missing_outputs_are_filled_in_orphans_dropped_and_other_reasoning_skipped() {
        let conversation = vec![
            Message::text(Role::User, "go", T),
            reasoning("gemini", json!({ "call": "c1", "signature": "gemini-only" })),
            action("c1", "ls"),
            Message::text(Role::User, "stop", T),
            observation("ghost", "x"),
        ];
        let sent = input(&conversation, true, PROVIDER);
        assert_eq!(sent[0], json!({ "role": "user", "content": TRIMMED_NOTE }));
        assert_eq!(sent[3]["type"], "function_call_output");
        assert_eq!(sent[3]["call_id"], "c1");
        assert_eq!(sent[4], json!({ "role": "user", "content": "stop" }));
        assert_eq!(sent.len(), 5);
        assert!(!serde_json::to_string(&sent).unwrap().contains("gemini-only"));
    }

    /// What the agent says or proposes beside its calls doesn't cost them their results.
    #[test]
    fn text_a_plan_or_reasoning_between_a_call_and_its_result_keeps_the_result() {
        let outputs = |conversation: &[Message]| -> Vec<(String, bool)> {
            input(conversation, false, PROVIDER)
                .iter()
                .filter(|i| i["type"] == "function_call_output")
                .map(|i| {
                    let output = i["output"].as_str().unwrap();
                    (i["call_id"].as_str().unwrap().to_string(), output.contains("no result was recorded"))
                })
                .collect()
        };
        let real = |id: &str| (id.to_string(), false);

        let plan = breacher_contracts::Plan { summary: "Fix it".into(), steps: vec![] };
        let beside_a_plan = [
            Message::text(Role::User, "go", T),
            action("c1", "ls"),
            Message { role: Role::Agent, content: Content::Plan { plan }, at: T },
            observation("c1", "a.rs"),
        ];
        assert_eq!(outputs(&beside_a_plan), [real("c1")]);

        let item = |id: &str| reasoning("openai", json!({ "type": "reasoning", "id": id, "summary": [] }));
        let interleaved = [
            Message::text(Role::User, "go", T),
            item("rs_1"),
            action("c1", "ls"),
            Message::text(Role::Agent, "and", T),
            item("rs_2"),
            action("c2", "pwd"),
            observation("c1", "a.rs"),
            observation("c2", "/w"),
        ];
        assert_eq!(outputs(&interleaved), [real("c1"), real("c2")]);

        // A step that starts after another's outputs still closes what that one left open.
        let lost = [
            Message::text(Role::User, "go", T),
            action("c1", "ls"),
            action("c2", "pwd"),
            observation("c1", "a.rs"),
            Message::text(Role::Agent, "next", T),
        ];
        assert_eq!(outputs(&lost), [real("c1"), ("c2".to_string(), true)]);
    }

    #[test]
    fn a_reasoning_item_with_nothing_after_it_is_left_out() {
        let cut = json!({ "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "ENC" });
        let kept = json!({ "type": "reasoning", "id": "rs_2", "summary": [], "encrypted_content": "ENC2" });
        let conversation = vec![
            Message::text(Role::User, "go", T),
            reasoning("openai", cut),
            Message::text(Role::User, "continue please", T),
            reasoning("openai", kept.clone()),
            Message::text(Role::Agent, "ok", T),
            reasoning("openai", json!({ "type": "reasoning", "id": "rs_3", "summary": [] })),
        ];
        let sent = input(&conversation, false, PROVIDER);
        let text = serde_json::to_string(&sent).unwrap();
        assert!(!text.contains("rs_1") && !text.contains("rs_3"), "{text}");
        assert_eq!(sent[1], json!({ "role": "user", "content": "continue please" }));
        assert_eq!(sent[2], kept, "followed by the reply, so it stays");
        assert_eq!(sent.last().unwrap(), &json!({ "role": "user", "content": "[Continue.]" }));
    }

    #[test]
    fn tools_are_flat_and_not_strict() {
        let definition = json!({ "name": "exec", "description": "Run.", "input_schema": { "type": "object" } });
        assert_eq!(
            function_tool(&definition),
            json!({ "type": "function", "name": "exec", "description": "Run.", "parameters": { "type": "object" }, "strict": false })
        );
    }
}
