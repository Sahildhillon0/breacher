//! What each OpenAI-compatible provider does differently from plain Chat Completions, in one
//! place (D-101). Checked against each provider's docs on 2026-12-02:
//!
//! * **Mistral** (docs.mistral.ai/api/endpoint/chat, /capabilities/function_calling): tool-call
//!   ids must be 9 letters or digits (the API's own error says so; the reference only shows
//!   `"D681PevKs"`), so every id is rewritten to one, the same way each time; no documented flow
//!   has a user message right after a tool result, so an assistant turn goes between; there is no
//!   `stream_options` (usage comes in the last chunk); the model list says which models call
//!   functions (`capabilities.function_calling`).
//! * **Groq** (console.groq.com/docs/tool-use, /api-reference): plain Chat Completions; usage may
//!   also come as `x_groq.usage` in the last chunk; the model list doesn't say which models call
//!   tools.
//! * **A custom server** the user names: plain Chat Completions, assumed.

use serde_json::{Value, json};

use crate::providers::common::ids;

/// How a provider's Chat Completions differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Quirks {
    /// Tool-call ids must be exactly 9 ASCII letters or digits (Mistral).
    pub nine_char_ids: bool,
    /// A user message may not follow a tool result directly (Mistral).
    pub no_user_after_tool: bool,
    /// `stream_options.include_usage` isn't accepted (Mistral: usage comes anyway).
    pub no_stream_options: bool,
    /// Whose price table applies, if any.
    pub prices: Prices,
}

/// The price table a provider's models are looked up in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Prices {
    /// No table: cost is unknown (`None`) unless the server reports it.
    #[default]
    None,
    /// Mistral's (docs.mistral.ai/inference/pricing).
    Mistral,
    /// Groq's (console.groq.com/docs/models).
    Groq,
}

/// What an assistant says between a tool result and the user's next message (Mistral).
const BETWEEN: &str = "[Tool results received.]";

/// Rewrites the rendered `messages` for the provider.
pub(crate) fn apply(messages: &mut Vec<Value>, quirks: Quirks) {
    if quirks.nine_char_ids {
        for message in messages.iter_mut() {
            if let Some(calls) = message["tool_calls"].as_array_mut() {
                for call in calls {
                    if let Some(id) = call["id"].as_str() {
                        call["id"] = json!(nine_chars(id));
                    }
                }
            }
            if let Some(id) = message["tool_call_id"].as_str() {
                message["tool_call_id"] = json!(nine_chars(id));
            }
        }
    }
    if quirks.no_user_after_tool {
        let mut i = 1;
        while i < messages.len() {
            if messages[i - 1]["role"] == "tool" && messages[i]["role"] == "user" {
                messages.insert(i, json!({ "role": "assistant", "content": BETWEEN }));
                i += 1;
            }
            i += 1;
        }
    }
}

/// A 9-character id for `id`: itself when it already is one, else a hash of it in base 62, so
/// a call and its result always map to the same id and different calls (almost surely) don't.
pub(crate) fn nine_chars(id: &str) -> String {
    if id.len() == 9 && id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return id.to_string();
    }
    // 62^9 ≈ 1.35e16 ids, enough for one conversation's calls.
    ids::base62(ids::fnv1a(id.as_bytes()), 9)
}

/// Prices in thousandths of a micro-dollar per token (`$1 / MTok` = 1000): input, output.
fn rates(prices: Prices, model: &str) -> Option<(u64, u64)> {
    match prices {
        Prices::None => None,
        // docs.mistral.ai/inference/pricing, read 2026-12-02; the `-latest` aliases name the
        // models that page prices. Devstral, Codestral and Medium had no price shown.
        Prices::Mistral => Some(match model {
            "mistral-large-latest" => (700, 2_100),
            "mistral-small-latest" => (150, 600),
            "magistral-medium-latest" => (2_000, 5_000),
            "magistral-small-latest" => (500, 1_500),
            "ministral-14b-latest" => (200, 200),
            "ministral-8b-latest" => (150, 150),
            "ministral-3b-latest" => (100, 100),
            _ => return None,
        }),
        // console.groq.com/docs/models, read 2026-12-02; Llama models are "contact sales".
        Prices::Groq => Some(match model {
            "openai/gpt-oss-120b" => (330, 710),
            "openai/gpt-oss-20b" => (170, 360),
            _ => return None,
        }),
    }
}

/// A step's cost in micro-dollars, or `None` when the model isn't in the provider's table.
pub(crate) fn cost_micro_usd(prices: Prices, model: &str, input: u64, output: u64) -> Option<u64> {
    let (input_rate, output_rate) = rates(prices, model)?;
    Some((input * input_rate + output * output_rate).div_ceil(1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_become_nine_characters_the_same_way_every_time() {
        assert_eq!(nine_chars("D681PevKs"), "D681PevKs", "a Mistral id stays");
        let id = nine_chars("toolu_01A09q90qw90lq917835lq9");
        assert_eq!(id.len(), 9);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(id, nine_chars("toolu_01A09q90qw90lq917835lq9"));
        assert_ne!(nine_chars("call_1"), nine_chars("call_2"));
    }

    #[test]
    fn mistral_gets_nine_character_ids_and_an_assistant_turn_before_the_user() {
        let mut messages = vec![
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": null, "tool_calls": [{ "id": "call_0", "type": "function", "function": { "name": "exec", "arguments": "{}" } }] }),
            json!({ "role": "tool", "tool_call_id": "call_0", "content": "ok" }),
            json!({ "role": "user", "content": "and now?" }),
        ];
        apply(&mut messages, Quirks { nine_char_ids: true, no_user_after_tool: true, ..Quirks::default() });
        let id = messages[1]["tool_calls"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(id.len(), 9);
        assert_eq!(messages[2]["tool_call_id"], id.as_str(), "the result keeps pointing at its call");
        assert_eq!(messages[3], json!({ "role": "assistant", "content": BETWEEN }));
        assert_eq!(messages[4]["role"], "user");

        let mut plain = messages.clone();
        apply(&mut plain, Quirks::default());
        assert_eq!(plain, messages, "no quirks, no change");
    }

    #[test]
    fn prices_come_from_each_providers_table_and_unknown_models_have_none() {
        assert_eq!(cost_micro_usd(Prices::Mistral, "mistral-large-latest", 1_000_000, 1_000_000), Some(2_800_000));
        assert_eq!(cost_micro_usd(Prices::Groq, "openai/gpt-oss-20b", 1_000_000, 0), Some(170_000));
        assert_eq!(cost_micro_usd(Prices::Groq, "llama-3.3-70b-versatile", 1, 1), None);
        assert_eq!(cost_micro_usd(Prices::None, "anything", 1, 1), None);
    }
}
