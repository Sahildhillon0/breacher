//! HTTP statuses and Gemini error bodies → [`BrainError`]. Error text never contains the key.
//!
//! Bodies are `{"error": {"code", "message", "status", "details": [...]}}`
//! (aistudio.google.com/docs/api-errors, read 2026-12-02). A bad key is a 400 whose details say
//! `API_KEY_INVALID`; 402 is prepaid credit used up and isn't worth retrying.

use breacher_contracts::BrainError;
use serde_json::Value;

use crate::providers::common::scrub;

/// The most characters shown of a used-up quota's message.
const MAX_QUOTA_MESSAGE: usize = 300;

/// A non-200 response.
pub(crate) fn from_status(status: u16, retry_after: Option<&str>, body: &[u8], key: &str) -> BrainError {
    let error = serde_json::from_slice::<Value>(body).map(|v| v["error"].clone()).unwrap_or(Value::Null);
    let message = scrub(error["message"].as_str().unwrap_or(&format!("HTTP {status}")), key);
    let reason = |wanted: &str| {
        error["details"].as_array().is_some_and(|details| details.iter().any(|d| d["reason"].as_str() == Some(wanted)))
    };
    match status {
        400 if reason("API_KEY_INVALID") => BrainError::Auth(format!("Google rejected the key: {message}")),
        401 | 403 => BrainError::Auth(message),
        402 => BrainError::Provider(format!("the Gemini account's prepaid credit is used up: {message}")),
        429 if is_daily_quota(&error) => {
            BrainError::Provider(format!("the Gemini quota for today is used up (HTTP 429): {}", first_line(&message)))
        }
        429 => {
            BrainError::RateLimited { retry_after_ms: retry_after.and_then(seconds).or_else(|| retry_delay(&error)) }
        }
        400 if is_context_too_long(&message) => BrainError::ContextTooLarge { window: None },
        404 => BrainError::Provider(format!("not found (HTTP 404): {message}")),
        _ => BrainError::Provider(format!("HTTP {status}: {message}")),
    }
}

/// Whether a 429 is a per-day quota used up, which the short `retryDelay` sent with it doesn't
/// clear. Read from the violation's `quotaId`: the message says "quota" for a per-minute limit too.
fn is_daily_quota(error: &Value) -> bool {
    let details = error["details"].as_array().into_iter().flatten();
    details
        .filter_map(|detail| detail["violations"].as_array())
        .flatten()
        .filter_map(|violation| violation["quotaId"].as_str())
        .any(|id| id.to_lowercase().contains("perday"))
}

/// Google's quota message goes on for several lines, with links and metrics.
fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or_default().chars().take(MAX_QUOTA_MESSAGE).collect()
}

/// An `error` object inside the stream.
pub(crate) fn from_stream_error(error: &Value, key: &str) -> BrainError {
    let message = scrub(error["message"].as_str().unwrap_or("no message"), key);
    if is_context_too_long(&message) {
        BrainError::ContextTooLarge { window: None }
    } else {
        BrainError::Provider(message)
    }
}

fn is_context_too_long(message: &str) -> bool {
    let message = message.to_lowercase();
    ["exceeds the maximum number of tokens", "input token count", "context window", "too many tokens"]
        .iter()
        .any(|phrase| message.contains(phrase))
}

fn seconds(value: &str) -> Option<u64> {
    let seconds: f64 = value.trim().trim_end_matches('s').parse().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u64)
}

/// `RetryInfo.retryDelay` (`"12s"`) in the error's details.
fn retry_delay(error: &Value) -> Option<u64> {
    error["details"].as_array()?.iter().find_map(|d| d["retryDelay"].as_str().and_then(seconds))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const KEY: &str = "AIzaSyTestKeyNeverShown0123456789";

    fn body(code: u16, status: &str, message: &str, details: Value) -> Vec<u8> {
        serde_json::to_vec(
            &json!({ "error": { "code": code, "message": message, "status": status, "details": details } }),
        )
        .unwrap()
    }

    #[test]
    fn a_used_up_daily_quota_says_so_and_a_minute_limit_stays_a_rate_limit() {
        let quota = |id: &str| {
            let message = "You exceeded your current quota, please check your plan and billing details.\n* Quota \
                           exceeded for metric: generate_content_free_tier_requests, limit: 250";
            let details = json!([
                { "@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [{ "quotaId": id }] },
                { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "34s" }
            ]);
            from_status(429, None, &body(429, "RESOURCE_EXHAUSTED", message, details), KEY)
        };
        assert_eq!(
            quota("GenerateRequestsPerDayPerProjectPerModel-FreeTier"),
            BrainError::Provider(
                "the Gemini quota for today is used up (HTTP 429): You exceeded your current quota, please check \
                 your plan and billing details."
                    .into()
            )
        );
        assert_eq!(
            quota("GenerateRequestsPerMinutePerProjectPerModel-FreeTier"),
            BrainError::RateLimited { retry_after_ms: Some(34_000) }
        );
    }

    #[test]
    fn statuses_and_details_map_and_the_key_never_shows() {
        let bad_key = body(
            400,
            "INVALID_ARGUMENT",
            &format!("API key not valid: {KEY}"),
            json!([{ "reason": "API_KEY_INVALID" }]),
        );
        let err = from_status(400, None, &bad_key, KEY);
        assert!(matches!(&err, BrainError::Auth(m) if m.contains("API key not valid")), "{err:?}");
        assert!(!err.to_string().contains(KEY));
        assert!(matches!(
            from_status(403, None, &body(403, "PERMISSION_DENIED", "no", json!([])), KEY),
            BrainError::Auth(_)
        ));
        let limited = body(
            429,
            "RESOURCE_EXHAUSTED",
            "quota",
            json!([{ "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s" }]),
        );
        assert_eq!(from_status(429, None, &limited, KEY), BrainError::RateLimited { retry_after_ms: Some(12_000) });
        assert_eq!(from_status(429, Some("3"), &limited, KEY), BrainError::RateLimited { retry_after_ms: Some(3_000) });
        let credit = from_status(402, None, &body(402, "RESOURCE_EXHAUSTED", "credit", json!([])), KEY);
        assert!(credit.to_string().contains("prepaid credit"), "{credit}");
        let long = body(
            400,
            "INVALID_ARGUMENT",
            "The input token count (2000000) exceeds the maximum number of tokens allowed (1048576).",
            json!([]),
        );
        assert_eq!(from_status(400, None, &long, KEY), BrainError::ContextTooLarge { window: None });
        assert_eq!(from_status(503, None, b"down", KEY), BrainError::Provider("HTTP 503: HTTP 503".into()));
        assert!(!from_stream_error(&json!({ "message": KEY }), KEY).to_string().contains(KEY));
    }
}
