//! `streamGenerateContent?alt=sse` chunks → [`BrainEvent`]s.
//!
//! Each chunk is a `GenerateContentResponse`: `candidates[0].content.parts` (text, `thought`
//! summaries, `functionCall`s, each maybe with a `thoughtSignature`), a `finishReason` on the
//! last, and `usageMetadata`. Text is passed on live; the rest is held until the stream ends and
//! emitted in order: a text's signature as `Reasoning`, the text as `Say`, then for each call its
//! signature as `Reasoning` and the call as `Act`, then `Done` unless the step called tools, then
//! `Usage`. A signature may come in a part whose text is empty, so the whole stream is read.

use std::time::{SystemTime, UNIX_EPOCH};

use breacher_contracts::{BrainError, BrainEvent, Intent, ProviderId, Usage};
use serde_json::{Value, json};

use super::{PROVIDER, errors, pricing};
use crate::providers::common::tools::{self, ToolMap};

struct Call {
    id: String,
    name: String,
    args: Value,
    signature: Option<String>,
}

/// Decodes one response stream.
pub(crate) struct Decoder {
    tools: ToolMap,
    key: String,
    model: String,
    text: String,
    /// The signature that came with the text (or on an empty part after it).
    text_signature: Option<String>,
    calls: Vec<Call>,
    finish_reason: Option<String>,
    usage: Option<pricing::Tokens>,
    finished: bool,
    /// Ids for calls Gemini sent without one (2.x models): unique to this answer and session.
    stamp: u128,
    /// Whose reasoning this is: `gemini`, or `vertex` (D-115), so each sends back only its own.
    own: &'static str,
    /// Priced from the Gemini API's table; not on Vertex AI, which prices it its own way.
    priced: bool,
}

/// What one event produced.
pub(crate) type Items = Vec<Result<BrainEvent, BrainError>>;

impl Decoder {
    pub(crate) fn new(tools: ToolMap, key: String, model: String) -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
        Self {
            tools,
            key,
            model,
            text: String::new(),
            text_signature: None,
            calls: Vec::new(),
            finish_reason: None,
            usage: None,
            finished: false,
            stamp,
            own: PROVIDER,
            priced: true,
        }
    }

    /// Through Vertex AI (D-115): its reasoning tagged `vertex`, and no price.
    pub(crate) fn vertex(self) -> Self {
        Self { own: super::VERTEX, priced: false, ..self }
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    /// One SSE `data` payload.
    pub(crate) fn on_event(&mut self, data: &str) -> Items {
        if self.finished {
            return Vec::new();
        }
        let chunk: Value = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(_) => return vec![Err(malformed("a chunk is not valid JSON"))],
        };
        if !chunk["error"].is_null() {
            self.finished = true;
            return vec![Err(errors::from_stream_error(&chunk["error"], &self.key))];
        }
        if let Some(usage) = chunk.get("usageMetadata").filter(|u| u.is_object()) {
            self.usage = Some(pricing::Tokens::from_metadata(usage));
        }
        let mut items = Vec::new();
        // A prompt blocked before any answer: no candidates, a block reason.
        if let Some(reason) = chunk["promptFeedback"]["blockReason"].as_str() {
            self.finished = true;
            items.extend(self.usage_event());
            items.push(Err(BrainError::Provider(format!("Gemini blocked the prompt ({reason})"))));
            return items;
        }
        let Some(candidate) = chunk["candidates"].as_array().and_then(|c| c.first()) else { return items };
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for part in parts {
                let signature = part["thoughtSignature"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                if !part["functionCall"].is_null() {
                    let call = &part["functionCall"];
                    let id = call["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("gemini-{:x}-{}", self.stamp, self.calls.len()));
                    self.calls.push(Call {
                        id,
                        name: call["name"].as_str().unwrap_or_default().to_string(),
                        args: if call["args"].is_null() { json!({}) } else { call["args"].clone() },
                        signature,
                    });
                    continue;
                }
                // A thought summary is the model's private reasoning: never shown or said.
                if part["thought"].as_bool() == Some(true) {
                    if signature.is_some() && self.calls.is_empty() {
                        self.text_signature = signature;
                    }
                    continue;
                }
                if let Some(piece) = part["text"].as_str().filter(|p| !p.is_empty()) {
                    self.text.push_str(piece);
                    items.push(Ok(BrainEvent::TextDelta { text: piece.to_string() }));
                }
                if signature.is_some() {
                    self.text_signature = signature;
                }
            }
        }
        if let Some(reason) = candidate["finishReason"].as_str() {
            self.finish_reason = Some(reason.to_string());
        }
        items
    }

    /// The body ended: the answer, after a finish reason; otherwise the stream was cut.
    pub(crate) fn on_end(&mut self) -> Items {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        if self.finish_reason.is_some() {
            return self.finish();
        }
        vec![Err(BrainError::Network("the response stream ended before the answer finished".into()))]
    }

    fn usage_event(&self) -> Option<Result<BrainEvent, BrainError>> {
        let tokens = self.usage?;
        let usage = Usage {
            input_tokens: tokens.input(),
            output_tokens: tokens.output(),
            cached_tokens: tokens.cached,
            cost_micro_usd: if self.priced { pricing::cost_micro_usd(&self.model, &tokens) } else { None },
        };
        Some(Ok(BrainEvent::Usage { usage }))
    }

    fn reasoning(&self, data: Value) -> Result<BrainEvent, BrainError> {
        Ok(BrainEvent::Reasoning { provider: ProviderId::new(self.own), data })
    }

    fn finish(&mut self) -> Items {
        let reason = self.finish_reason.clone().unwrap_or_default();
        let mut items: Items = Vec::new();
        let refused = match reason.as_str() {
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "LANGUAGE" => {
                Some(format!("Gemini blocked the answer ({reason})"))
            }
            "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "MALFORMED_RESPONSE" => {
                Some(format!("malformed response stream: Gemini reported {reason}"))
            }
            "TOO_MANY_TOOL_CALLS" => Some("Gemini made more tool calls in one step than it allows".to_string()),
            "MISSING_THOUGHT_SIGNATURE" => {
                Some("Gemini refused the history: a tool call is missing its thought signature".to_string())
            }
            _ => None,
        };
        if let Some(why) = refused {
            items.extend(self.usage_event());
            items.push(Err(BrainError::Provider(why)));
            return items;
        }
        let text = std::mem::take(&mut self.text);
        let text_signature = self.text_signature.take();
        if !text.trim().is_empty() {
            if let Some(signature) = text_signature {
                // Right before the text it belongs to: it goes back on that text's part.
                items.push(self.reasoning(json!({ "text": true, "signature": signature })));
            }
            items.push(Ok(BrainEvent::Intent { intent: Intent::Say { text } }));
        }
        let truncated = reason == "MAX_TOKENS";
        let mut acted = false;
        if !truncated {
            for call in std::mem::take(&mut self.calls) {
                if !call.args.is_object() {
                    items.extend(self.usage_event());
                    items.push(Err(malformed("a tool call's arguments are not an object")));
                    return items;
                }
                match tools::to_intent(&self.tools, &call.name, call.id.clone(), call.args) {
                    Ok(intent) => {
                        if let Some(signature) = call.signature {
                            items.push(self.reasoning(json!({ "call": call.id, "signature": signature })));
                        }
                        acted = true;
                        items.push(Ok(BrainEvent::Intent { intent }));
                    }
                    Err(err) => {
                        items.extend(self.usage_event());
                        items.push(Err(err));
                        return items;
                    }
                }
            }
        }
        if !acted {
            let summary = match reason.as_str() {
                "STOP" | "" => "done".to_string(),
                "MAX_TOKENS" => "stopped: output limit".to_string(),
                other => format!("stopped: {}", other.to_lowercase()),
            };
            items.push(Ok(BrainEvent::Intent { intent: Intent::Done { summary } }));
        }
        items.extend(self.usage_event());
        items
    }
}

fn malformed(why: &str) -> BrainError {
    BrainError::Provider(format!("malformed response stream: {why}"))
}
