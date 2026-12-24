//! What a step cost, from OpenAI's price table, standard tier, up to 272K tokens of context
//! (<https://developers.openai.com/api/docs/pricing>, read 2026-12-02). Reasoning tokens are
//! output tokens.
//!
//! A model that isn't listed costs `None`: never a guess. Ids are matched exactly, plus dated
//! snapshots of a listed id (`gpt-5.4-2026-03-05`).

use serde_json::Value;

/// Prices in thousandths of a micro-dollar per token (`$1 / MTok` = 1000).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rates {
    input: u64,
    cached: u64,
    output: u64,
}

const fn rates(input: u64, cached: u64, output: u64) -> Rates {
    Rates { input, cached, output }
}

/// Past this many tokens of context the table above doesn't apply: no price is guessed.
const STANDARD_CONTEXT: u64 = 272_000;

fn table(model: &str) -> Option<Rates> {
    Some(match model {
        "gpt-6.2-astra" => rates(8_000, 400, 40_000),
        "gpt-6.2-sol" => rates(2_000, 100, 10_000),
        "gpt-6.1-terra" => rates(1_000, 50, 5_000),
        "gpt-6-luna" => rates(100, 10, 500),
        "gpt-5.5" => rates(5_000, 500, 30_000),
        "gpt-5.4" => rates(2_500, 250, 15_000),
        "gpt-5.4-mini" => rates(750, 75, 4_500),
        "gpt-5.4-nano" => rates(200, 20, 1_250),
        "gpt-5-mini" => rates(250, 25, 2_000),
        _ => return None,
    })
}

/// A dated snapshot (`<id>-YYYY-MM-DD`) is priced as its model.
fn base(model: &str) -> &str {
    let bytes = model.as_bytes();
    let dated = bytes.len() > 11
        && bytes[bytes.len() - 11] == b'-'
        && model[bytes.len() - 10..]
            .chars()
            .enumerate()
            .all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() });
    if dated { &model[..bytes.len() - 11] } else { model }
}

/// Token counts of one step, from `usage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Tokens {
    /// Every input token, cached included.
    pub(crate) input: u64,
    pub(crate) cached: u64,
    /// Every output token, reasoning included.
    pub(crate) output: u64,
}

impl Tokens {
    pub(crate) fn from_usage(usage: &Value) -> Self {
        Self {
            input: usage["input_tokens"].as_u64().unwrap_or(0),
            cached: usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
            output: usage["output_tokens"].as_u64().unwrap_or(0),
        }
    }
}

/// The cost in micro-dollars, or `None` if the model's price isn't known.
pub(crate) fn cost_micro_usd(model: &str, tokens: &Tokens) -> Option<u64> {
    if tokens.input > STANDARD_CONTEXT {
        return None;
    }
    let rates = table(base(model))?;
    let cached = tokens.cached.min(tokens.input);
    let thousandths = (tokens.input - cached) * rates.input + cached * rates.cached + tokens.output * rates.output;
    Some(thousandths.div_ceil(1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_follow_the_table_and_unknown_or_long_contexts_have_none() {
        let tokens = Tokens { input: 200_000, cached: 100_000, output: 10_000 };
        assert_eq!(cost_micro_usd("gpt-5.4", &tokens), Some(250_000 + 25_000 + 150_000));
        assert_eq!(cost_micro_usd("gpt-5.4-2026-03-05", &tokens), Some(425_000), "a dated snapshot");
        assert_eq!(cost_micro_usd("gpt-5.4-pro", &tokens), None);
        assert_eq!(cost_micro_usd("gpt-5.4", &Tokens { input: 300_000, ..tokens }), None, "past the standard context");
    }
}
