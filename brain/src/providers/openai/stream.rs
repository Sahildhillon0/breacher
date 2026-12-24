//! Responses API stream events → [`BrainEvent`]s.
//!
//! Every event's data has a `type`. Text arrives as `response.output_text.delta` (passed on live);
//! each finished output item as `response.output_item.done`: `reasoning` (kept and sent back),
//! `function_call` (`call_id`, `name`, `arguments` as a JSON string) or `message`. The stream ends
//! with `response.completed`, `response.incomplete` (the output limit, or a filter) or
//! `response.failed`; an `error` event is an error. A refusal comes as `response.refusal.delta` and
//! is the answer's text. At the end, each item in the order it arrived (reasoning as `Reasoning`, a
//! message as `Say`, a call as `Act`), then `Done` unless the step called tools, then `Usage`.

use breacher_contracts::{BrainError, BrainEvent, Intent, ProviderId, Usage};
use serde_json::Value;

use super::{PROVIDER, pricing};
use crate::providers::common::scrub;
use crate::providers::common::tools::{self, ToolMap};
use crate::providers::openai_compat::errors;

/// How the response ended.
enum End {
    Completed,
    /// `incomplete_details.reason`.
    Incomplete(String),
}

/// One finished output item.
enum Item {
    Reasoning(Value),
    Text(String),
    Call { id: String, name: String, arguments: String },
}

/// Decodes one response stream.
pub(crate) struct Decoder {
    tools: ToolMap,
    key: String,
    model: String,
    /// The current message's text, until its item is finished.
    text: String,
    /// Where the last piece of text belonged: its output item, and whether it was a refusal.
    part: Option<(Option<u64>, bool)>,
    items: Vec<Item>,
    usage: Option<pricing::Tokens>,
    end: Option<End>,
    finished: bool,
    /// Whose reasoning this is: `openai`, or `azure` (D-115), so each sends back only its own.
    own: &'static str,
    /// Priced from OpenAI's table; not on Azure, which prices it its own way.
    priced: bool,
}

/// What one event produced.
pub(crate) type Items = Vec<Result<BrainEvent, BrainError>>;

impl Decoder {
    pub(crate) fn new(tools: ToolMap, key: String, model: String) -> Self {
        Self {
            tools,
            key,
            model,
            text: String::new(),
            part: None,
            items: Vec::new(),
            usage: None,
            end: None,
            finished: false,
            own: PROVIDER,
            priced: true,
        }
    }

    /// Through Azure (D-115): its reasoning tagged `azure`, and no price.
    pub(crate) fn azure(self) -> Self {
        Self { own: super::AZURE, priced: false, ..self }
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    /// One SSE `data` payload.
    pub(crate) fn on_event(&mut self, data: &str) -> Items {
        if self.finished {
            return Vec::new();
        }
        let event: Value = match serde_json::from_str(data) {
            Ok(event) => event,
            Err(_) => return vec![Err(malformed("an event is not valid JSON"))],
        };
        match event["type"].as_str().unwrap_or_default() {
            kind @ ("response.output_text.delta" | "response.refusal.delta") => {
                let Some(piece) = event["delta"].as_str().filter(|p| !p.is_empty()) else { return Vec::new() };
                let part = (event["output_index"].as_u64(), kind == "response.refusal.delta");
                let mut live = piece.to_string();
                // Another message, or a refusal after text, is a paragraph of its own.
                if self.part.replace(part).is_some_and(|last| last != part) {
                    live.insert_str(0, "\n\n");
                    if !self.text.is_empty() {
                        self.text.push_str("\n\n");
                    }
                }
                self.text.push_str(piece);
                vec![Ok(BrainEvent::TextDelta { text: live })]
            }
            "response.output_item.done" => {
                let item = &event["item"];
                let field = |name: &str| item[name].as_str().unwrap_or_default().to_string();
                if item["type"] == "message" && self.text.trim().is_empty() {
                    self.text = message_text(item); // It came whole, with no deltas.
                }
                self.end_text();
                match item["type"].as_str() {
                    Some("reasoning") => self.items.push(Item::Reasoning(item.clone())),
                    Some("function_call") => self.items.push(Item::Call {
                        id: field("call_id"),
                        name: field("name"),
                        arguments: field("arguments"),
                    }),
                    _ => {}
                }
                Vec::new()
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                if response["usage"].is_object() {
                    self.usage = Some(pricing::Tokens::from_usage(&response["usage"]));
                }
                self.end = Some(match response["incomplete_details"]["reason"].as_str() {
                    Some(reason) => End::Incomplete(reason.to_string()),
                    None => End::Completed,
                });
                self.finished = true;
                self.finish()
            }
            "response.failed" => {
                self.finished = true;
                let error = &event["response"]["error"];
                vec![Err(errors::from_stream_error(error, &self.key))]
            }
            "error" => {
                self.finished = true;
                let message = event["message"].as_str().or(event["error"]["message"].as_str()).unwrap_or("no message");
                vec![Err(BrainError::Provider(scrub(message, &self.key)))]
            }
            _ => Vec::new(),
        }
    }

    /// The body ended without a final event: the stream was cut.
    pub(crate) fn on_end(&mut self) -> Items {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        vec![Err(BrainError::Network("the response stream ended before the answer finished".into()))]
    }

    fn usage_event(&self) -> Option<Result<BrainEvent, BrainError>> {
        let tokens = self.usage?;
        let usage = Usage {
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cached_tokens: tokens.cached,
            cost_micro_usd: if self.priced { pricing::cost_micro_usd(&self.model, &tokens) } else { None },
        };
        Some(Ok(BrainEvent::Usage { usage }))
    }

    /// The text so far becomes an item of its own.
    fn end_text(&mut self) {
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            self.items.push(Item::Text(text));
        }
    }

    fn finish(&mut self) -> Items {
        let mut items: Items = Vec::new();
        let reason = match &self.end {
            Some(End::Incomplete(reason)) => reason.clone(),
            _ => String::new(),
        };
        if reason == "content_filter" {
            items.extend(self.usage_event());
            items.push(Err(BrainError::Provider("OpenAI filtered the model's answer".into())));
            return items;
        }
        let truncated = !reason.is_empty();
        // A message cut off never gets its finished item.
        self.end_text();
        let mut acted = false;
        for item in std::mem::take(&mut self.items) {
            match item {
                Item::Text(text) => items.push(Ok(BrainEvent::Intent { intent: Intent::Say { text } })),
                // A cut step's calls never run, and its reasoning isn't kept: sent back without the
                // item that followed it, the API rejects it (D-100).
                Item::Reasoning(_) | Item::Call { .. } if truncated => {}
                Item::Reasoning(data) => {
                    items.push(Ok(BrainEvent::Reasoning { provider: ProviderId::new(self.own), data }));
                }
                Item::Call { id, name, arguments } => match self.call(id, &name, &arguments) {
                    Ok(intent) => {
                        acted = true;
                        items.push(Ok(BrainEvent::Intent { intent }));
                    }
                    Err(err) => {
                        items.extend(self.usage_event());
                        items.push(Err(err));
                        return items;
                    }
                },
            }
        }
        if !acted {
            let summary = match reason.as_str() {
                "" => "done".to_string(),
                "max_output_tokens" => "stopped: output limit".to_string(),
                other => format!("stopped: {other}"),
            };
            items.push(Ok(BrainEvent::Intent { intent: Intent::Done { summary } }));
        }
        items.extend(self.usage_event());
        items
    }

    fn call(&self, id: String, name: &str, arguments: &str) -> Result<Intent, BrainError> {
        if id.is_empty() {
            return Err(malformed("a tool call has no call_id"));
        }
        tools::read_call(&self.tools, name, id, arguments)
    }
}

/// A finished `message` item's text, its refusal included.
fn message_text(item: &Value) -> String {
    let parts = item["content"].as_array().into_iter().flatten();
    parts.filter_map(|part| part["text"].as_str().or(part["refusal"].as_str())).collect()
}

fn malformed(why: &str) -> BrainError {
    BrainError::Provider(format!("malformed response stream: {why}"))
}
