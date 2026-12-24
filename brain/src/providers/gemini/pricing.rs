//! What a step cost, from Google's price table for the Gemini API, Standard tier
//! (<https://aistudio.google.com/docs/pricing>, read 2026-12-02). Output includes thinking
//! tokens, which are billed at the output rate.
//!
//! A model that isn't listed costs `None`: never a guess. Ids are matched exactly, as the model
//! list names them.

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

/// Gemini 3.1 Pro charges more once a prompt exceeds this many tokens.
const PRO_3_1_THRESHOLD: u64 = 200_000;

fn table(model: &str, prompt_tokens: u64) -> Option<Rates> {
    Some(match model {
        "gemini-4-carbon" | "gemini-4-argon" => rates(4_000, 200, 20_000),
        "gemini-4-neon" => rates(3_000, 150, 15_000),
        "gemini-4-hydrogen" => rates(1_500, 75, 7_500),
        "gemini-3.1-pro-preview" if prompt_tokens > PRO_3_1_THRESHOLD => rates(4_000, 400, 18_000),
        "gemini-3.1-pro-preview" => rates(2_000, 200, 12_000),
        "gemini-3.8-flash" | "gemini-3.6-flash" => rates(750, 75, 3_750),
        // No cached price is listed for these: cached tokens are charged as input.
        "gemini-3-flash-preview" => rates(500, 500, 3_000),
        "gemini-3.1-flash-lite" | "gemini-3.1-flash-lite-preview" => rates(250, 250, 1_500),
        "gemini-3.5-flash-lite" => rates(300, 300, 2_500),
        "gemini-2.5-flash-lite" => rates(100, 100, 400),
        _ => return None,
    })
}

/// Token counts of one step, from `usageMetadata`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Tokens {
    /// The prompt, cached part included.
    pub(crate) prompt: u64,
    /// The part of the prompt served from the cache.
    pub(crate) cached: u64,
    /// Prompt tokens of built-in tool use.
    pub(crate) tool_prompt: u64,
    pub(crate) candidates: u64,
    pub(crate) thoughts: u64,
}

impl Tokens {
    pub(crate) fn from_metadata(usage: &Value) -> Self {
        let n = |field: &str| usage[field].as_u64().unwrap_or(0);
        Self {
            prompt: n("promptTokenCount"),
            cached: n("cachedContentTokenCount"),
            tool_prompt: n("toolUsePromptTokenCount"),
            candidates: n("candidatesTokenCount"),
            thoughts: n("thoughtsTokenCount"),
        }
    }

    /// Every input token.
    pub(crate) fn input(&self) -> u64 {
        self.prompt + self.tool_prompt
    }

    /// Every output token, thinking included.
    pub(crate) fn output(&self) -> u64 {
        self.candidates + self.thoughts
    }
}

/// The cost in micro-dollars, or `None` if the model's price isn't known.
pub(crate) fn cost_micro_usd(model: &str, tokens: &Tokens) -> Option<u64> {
    let rates = table(model, tokens.input())?;
    let cached = tokens.cached.min(tokens.input());
    let thousandths = (tokens.input() - cached) * rates.input + cached * rates.cached + tokens.output() * rates.output;
    Some(thousandths.div_ceil(1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_follow_the_table_thinking_is_output_and_unknown_models_have_none() {
        let tokens = Tokens { prompt: 1_000_000, cached: 0, tool_prompt: 0, candidates: 500_000, thoughts: 500_000 };
        assert_eq!(cost_micro_usd("gemini-3.8-flash", &tokens), Some(750_000 + 3_750_000));
        let cached = Tokens { cached: 1_000_000, ..tokens };
        assert_eq!(cost_micro_usd("gemini-3.8-flash", &cached), Some(75_000 + 3_750_000));
        let small = Tokens { prompt: 100_000, cached: 0, tool_prompt: 0, candidates: 0, thoughts: 0 };
        let big = Tokens { prompt: 300_000, ..small };
        assert_eq!(cost_micro_usd("gemini-3.1-pro-preview", &small), Some(200_000));
        assert_eq!(cost_micro_usd("gemini-3.1-pro-preview", &big), Some(1_200_000), "the long-prompt tier");
        assert_eq!(cost_micro_usd("gemini-2.5-pro", &tokens), None, "deprecated and rerouted: not guessed");
        assert_eq!(cost_micro_usd("gemini-9-ultra", &tokens), None);
    }
}
