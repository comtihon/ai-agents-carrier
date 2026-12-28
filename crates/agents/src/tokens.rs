//! What agents say they used, read into one meaning.
//!
//! Adapters disagree on whether `input_tokens` includes what came from the
//! prompt cache: Claude's leaves it out, Codex's and the ACP drafts have it
//! in. The total tells them apart, since it counts everything in all of them.

use carrier_core::ports::Usage;
use carrier_core::{json, Object, Value};
use serde::{Deserialize, Serialize};

/// Tokens used; the total is `input + output`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    /// All input, from the prompt cache or not.
    pub input: u64,
    /// The part of `input` that was read from the prompt cache.
    pub cached_input: u64,
    pub output: u64,
}

fn count(usage: &Value, names: &[&str]) -> Option<u64> {
    names.iter().find_map(|name| usage.get(name)?.as_u64())
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cached_input: self.cached_input.saturating_add(other.cached_input),
            output: self.output.saturating_add(other.output),
        }
    }

    /// Of an LLM call, whose `input_tokens` leaves the cache out.
    pub fn of_call(usage: &Usage) -> Self {
        Self {
            input: usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens,
            cached_input: usage.cache_read_tokens,
            output: usage.output_tokens,
        }
    }

    /// `None` when `usage` counts nothing: an agent that worked used tokens,
    /// so zeros are a missing report.
    pub fn read(usage: &Value) -> Option<Self> {
        let input = count(usage, &["input_tokens", "inputTokens"]);
        let output = count(usage, &["output_tokens", "outputTokens"]);
        let total = count(usage, &["total_tokens", "totalTokens"]);
        let apart_read = count(usage, &["cache_read_tokens", "cache_read_input_tokens"]);
        let apart_written = count(usage, &["cache_write_tokens", "cache_creation_input_tokens"]);
        let cached = apart_read.or_else(|| count(usage, &["cachedReadTokens", "cachedInputTokens"]));
        let (input, output) = (input.unwrap_or_default(), output.unwrap_or_default());
        let all_input = match total {
            Some(total) if total >= input.saturating_add(output) => total - output,
            _ => [apart_read, apart_written].into_iter().flatten().fold(input, u64::saturating_add),
        };
        let read = Self { input: all_input, cached_input: cached.unwrap_or_default().min(all_input), output };
        (read.total() > 0).then_some(read)
    }

    /// An agent's own tokens and those of its meta-LLM, from its final output.
    pub fn of_output(output: &Object) -> Option<Self> {
        Self::sum(["token_usage", "meta_token_usage"].iter().filter_map(|key| output.get(*key)))
    }

    /// `None` when none of them counts anything.
    pub fn sum<'a>(usages: impl IntoIterator<Item = &'a Value>) -> Option<Self> {
        usages.into_iter().filter_map(Self::read).reduce(Self::plus)
    }

    /// As steps report usage: `input_tokens` without what was cached.
    pub fn plain(&self) -> Value {
        let mut plain = json!({
            "input_tokens": self.input.saturating_sub(self.cached_input),
            "output_tokens": self.output,
            "total_tokens": self.total(),
        });
        if self.cached_input > 0 {
            plain["cache_read_tokens"] = self.cached_input.into();
        }
        plain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dialect_means_the_same() {
        let expected = Tokens { input: 100, cached_input: 60, output: 5 };
        for usage in [
            // Claude: the cache is counted apart.
            json!({"inputTokens": 30, "outputTokens": 5, "cachedReadTokens": 60, "cachedWriteTokens": 10, "totalTokens": 105}),
            // Codex and ACP: it is part of the input.
            json!({"inputTokens": 100, "outputTokens": 5, "cachedReadTokens": 60, "totalTokens": 105}),
            json!({"inputTokens": 100, "outputTokens": 5, "cachedInputTokens": 60}),
            // The Anthropic API.
            json!({"input_tokens": 30, "output_tokens": 5, "cache_read_input_tokens": 60, "cache_creation_input_tokens": 10}),
            expected.plain(),
        ] {
            assert_eq!(Tokens::read(&usage), Some(expected), "{usage}");
        }
        assert_eq!(Tokens::read(&json!({"total_tokens": 3})).map(|t| t.total()), Some(3));
        for nothing in [json!(null), json!({}), json!({"input_tokens": 0, "output_tokens": 0}), json!("x")] {
            assert_eq!(Tokens::read(&nothing), None, "{nothing}");
        }
    }
}
