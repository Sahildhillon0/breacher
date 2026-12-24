//! HTTP statuses and error bodies → [`BrainError`]. Error text never contains the key.
//!
//! OpenAI-style bodies are `{"error": {"message", "type", "code"}}`; some servers send
//! `{"error": "message"}` instead, and others (Mistral, vLLM) the message at the top, or a
//! `detail`.

use breacher_contracts::BrainError;
use serde_json::Value;

use crate::providers::common::scrub;

/// A non-200 response.
pub(crate) fn from_status(status: u16, retry_after: Option<&str>, body: &[u8], key: &str) -> BrainError {
    let error = match serde_json::from_slice::<Value>(body) {
        Ok(body) => error_in(&body),
        Err(_) => plain_text(body),
    };
    let said = message_of(&error).map(|message| scrub(&message, key));
    let with_reason = |what: String| match &said {
        Some(message) => format!("{what}: {message}"),
        None => what,
    };
    let message = said.clone().unwrap_or_else(|| format!("HTTP {status}"));
    match status {
        401 | 403 => BrainError::Auth(message),
        429 => {
            let retry_after_ms = retry_after.and_then(parse_retry_after);
            match rate_limit_reason(&error, key) {
                // A reason that says more than a bare 429 does (an upstream provider limiting, a
                // quota used up) is kept in the error; a provider's own generic message is not,
                // so its 429 stays RateLimited with the suggested wait.
                Some(why) if error["metadata"]["raw"].is_string() || is_quota_text(&why) => {
                    BrainError::Provider(format!("rate limited (HTTP 429): {why}"))
                }
                _ => BrainError::RateLimited { retry_after_ms },
            }
        }
        413 => BrainError::ContextTooLarge { window: None },
        400 | 422 if is_context_too_long(&message) => BrainError::ContextTooLarge { window: None },
        404 => BrainError::Provider(with_reason("not found (HTTP 404)".into())),
        _ => BrainError::Provider(with_reason(format!("HTTP {status}"))),
    }
}

/// The error in a JSON body, whatever the server's shape: `error`, else the body itself when it
/// has a `message`, else what `detail` says.
fn error_in(body: &Value) -> Value {
    if !body["error"].is_null() {
        return body["error"].clone();
    }
    if body.is_string() || body["message"].is_string() {
        return body.clone();
    }
    // Mistral puts a validation error's `detail` inside `message`.
    let detail = if body["message"]["detail"].is_null() { &body["detail"] } else { &body["message"]["detail"] };
    let Some(items) = detail.as_array() else { return detail.clone() };
    // Each item's `input` echoes the request, so only the place and the reason are read.
    let reasons = items.iter().filter_map(|item| {
        let why = item["msg"].as_str()?;
        let place: Vec<String> = item["loc"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|part| part.as_str().map_or_else(|| part.to_string(), str::to_string))
            .collect();
        Some(if place.is_empty() { why.to_string() } else { format!("{}: {why}", place.join(".")) })
    });
    let reasons: Vec<String> = reasons.collect();
    if reasons.is_empty() { Value::Null } else { Value::String(reasons.join("; ")) }
}

/// The first line of a body that isn't JSON; nothing from a proxy's HTML page.
fn plain_text(body: &[u8]) -> Value {
    let text = String::from_utf8_lossy(body);
    match text.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(line) if !line.starts_with('<') => Value::String(line.replace(char::is_control, " ")),
        _ => Value::Null,
    }
}

/// The error a stream's chunk carries, if it is one.
pub(crate) fn in_chunk(chunk: &Value) -> Option<Value> {
    (!chunk["error"].is_null() || chunk["object"] == "error").then(|| error_in(chunk))
}

/// An `error` object inside the stream.
pub(crate) fn from_stream_error(error: &Value, key: &str) -> BrainError {
    let message = scrub(&message_of(error).unwrap_or_else(|| "no message".into()), key);
    if is_context_too_long(&message) {
        BrainError::ContextTooLarge { window: None }
    } else {
        BrainError::Provider(message)
    }
}

/// Why a 429 happened, when the server says more than "rate limited": OpenRouter's upstream
/// provider's words, else the message.
fn rate_limit_reason(error: &Value, key: &str) -> Option<String> {
    let raw = error["metadata"]["raw"].as_str().map(str::to_string);
    let why = raw.or_else(|| message_of(error))?;
    let why = scrub(why.trim(), key);
    let plain = why.to_lowercase();
    (!why.is_empty() && plain != "rate limited" && plain != "rate limit exceeded" && plain != "too many requests")
        .then_some(why)
}

/// A 429 that waiting a few seconds won't clear: a daily (or monthly) quota, or credits, used up.
pub(crate) fn is_quota(err: &BrainError) -> bool {
    is_quota_text(&err.to_string())
}

/// The words that mean a used-up quota. Matched loosely on purpose: a false match only means
/// no retry, which fails safe (the step still fails with the server's reason).
fn is_quota_text(text: &str) -> bool {
    let text = text.to_lowercase();
    ["per-day", "per day", "daily", "per-month", "monthly", "quota", "credits", "insufficient"]
        .iter()
        .any(|word| text.contains(word))
}

fn message_of(error: &Value) -> Option<String> {
    error.as_str().or_else(|| error["message"].as_str()).map(str::to_string)
}

/// Wordings servers use when a model can't call tools (Ollama: "<model> does not support tools";
/// LM Studio and others vary), compared in lower case.
const NO_TOOLS: &[&str] = &[
    "does not support tools",
    "doesn't support tools",
    "does not support tool",
    "doesn't support tool",
    "tools are not supported",
    "tool use is not supported",
    "tool calling is not supported",
    "does not support function calling",
    "function calling is not supported",
];

/// Turns a server's "this model can't use tools" error, in any of its wordings, into a hint the
/// user can act on. Other errors pass through unchanged.
pub(crate) fn explain_no_tools(err: BrainError, model: &str) -> BrainError {
    let text = err.to_string().to_lowercase();
    if NO_TOOLS.iter().any(|phrase| text.contains(phrase)) {
        BrainError::Provider(format!(
            "`{}` can't use tools. Pick a tool-capable model (e.g. gpt-oss, qwen2.5/3, llama3.1+).",
            model.escape_debug()
        ))
    } else {
        err
    }
}

/// A 400 that means the prompt doesn't fit the model's context window.
fn is_context_too_long(message: &str) -> bool {
    let message = message.to_lowercase();
    ["context length", "context window", "maximum context", "too many tokens", "prompt is too long"]
        .iter()
        .any(|phrase| message.contains(phrase))
}

pub(crate) fn parse_retry_after(value: &str) -> Option<u64> {
    let seconds: f64 = value.trim().parse().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-or-test-key-1234567890";

    #[test]
    fn both_error_shapes_and_every_status_map() {
        let openai =
            br#"{"error":{"message":"Incorrect API key","type":"invalid_request_error","code":"invalid_api_key"}}"#;
        assert_eq!(from_status(401, None, openai, KEY), BrainError::Auth("Incorrect API key".into()));
        let ollama = br#"{"error":"model \"qwen9\" not found, try pulling it first"}"#;
        assert_eq!(
            from_status(404, None, ollama, KEY),
            BrainError::Provider("not found (HTTP 404): model \"qwen9\" not found, try pulling it first".into())
        );
        assert_eq!(from_status(429, Some("3"), b"", KEY), BrainError::RateLimited { retry_after_ms: Some(3000) });
        assert_eq!(from_status(413, None, b"", KEY), BrainError::ContextTooLarge { window: None });
        let too_long = br#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#;
        assert_eq!(from_status(400, None, too_long, KEY), BrainError::ContextTooLarge { window: None });
        assert_eq!(from_status(500, None, b"oops", KEY), BrainError::Provider("HTTP 500: oops".into()));
        assert_eq!(from_status(500, None, b"", KEY), BrainError::Provider("HTTP 500".into()));
        let page = b"<html><body>Bad gateway</body></html>";
        assert_eq!(from_status(502, None, page, KEY), BrainError::Provider("HTTP 502".into()), "a proxy's page");
    }

    #[test]
    fn a_message_or_detail_at_the_top_is_read() {
        let too_long = br#"{"object":"error","message":"Prompt is too large for model with 32768 maximum context length","type":"invalid_request_error"}"#;
        assert_eq!(from_status(400, None, too_long, KEY), BrainError::ContextTooLarge { window: None });
        let unauthorized = br#"{"message":"Unauthorized","request_id":"r1"}"#;
        assert_eq!(from_status(401, None, unauthorized, KEY), BrainError::Auth("Unauthorized".into()));
        let details =
            br#"{"detail":[{"loc":["body","messages",0],"msg":"Field required","input":"THE PROMPT"},{"msg":"bad field"}]}"#;
        assert_eq!(
            from_status(422, None, details, KEY),
            BrainError::Provider("HTTP 422: body.messages.0: Field required; bad field".into())
        );
        let nested = br#"{"object":"error","message":{"detail":[{"loc":["body","tools"],"msg":"too many"}]}}"#;
        assert_eq!(from_status(422, None, nested, KEY), BrainError::Provider("HTTP 422: body.tools: too many".into()));
        let plain = br#"{"detail":"Not Found"}"#;
        assert_eq!(from_status(404, None, plain, KEY), BrainError::Provider("not found (HTTP 404): Not Found".into()));
        // A burst is still waited out; a used-up quota isn't.
        let burst = br#"{"message":"Requests rate limit exceeded"}"#;
        assert_eq!(from_status(429, None, burst, KEY), BrainError::RateLimited { retry_after_ms: None });
        let quota = br#"{"message":"Monthly quota used up"}"#;
        assert!(is_quota(&from_status(429, None, quota, KEY)));
    }

    #[test]
    fn a_model_without_tools_gets_a_hint_in_every_wording() {
        let ollama = br#"{"error":"registry.ollama.ai/library/gemma:2b does not support tools"}"#;
        let lm_studio = br#"{"error":{"message":"Error rendering prompt with jinja template: Tool use is not supported in this model"}}"#;
        for body in [&ollama[..], &lm_studio[..]] {
            let err = explain_no_tools(from_status(400, None, body, KEY), "gemma:2b");
            assert_eq!(
                err,
                BrainError::Provider(
                    "`gemma:2b` can't use tools. Pick a tool-capable model (e.g. gpt-oss, qwen2.5/3, llama3.1+)."
                        .into()
                ),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        let streamed = from_stream_error(&serde_json::json!({ "message": "This model DOES NOT SUPPORT TOOLS" }), KEY);
        assert!(explain_no_tools(streamed, "m").to_string().contains("can't use tools"));
        let other = from_status(500, None, b"oops", KEY);
        assert_eq!(explain_no_tools(other.clone(), "m"), other, "other errors pass through");
    }

    #[test]
    fn the_key_never_appears() {
        let body = format!(r#"{{"error":{{"message":"bad key {KEY}"}}}}"#);
        assert!(!from_status(401, None, body.as_bytes(), KEY).to_string().contains(KEY));
        assert!(!from_status(500, None, format!("bad key {KEY}").as_bytes(), KEY).to_string().contains(KEY));
        assert!(!from_stream_error(&serde_json::json!({ "message": KEY }), KEY).to_string().contains(KEY));
    }
}
