//! Small helpers for free text.

use regex::{Regex, RegexBuilder};

/// A case-insensitive pattern known at compile time. An invalid pattern
/// matches nothing; the tests compile every pattern of the crate.
pub(crate) fn pattern(source: &str) -> Regex {
    RegexBuilder::new(source).case_insensitive(true).build().unwrap_or_else(|e| {
        tracing::error!("invalid built-in pattern {source:?}: {e}");
        never()
    })
}

#[allow(clippy::expect_used)] // an empty character class is a valid pattern
fn never() -> Regex {
    Regex::new(r"[^\s\S]").expect("valid pattern")
}

/// At most `max` characters, cut at a character boundary.
pub(crate) fn clip(text: &str, max: usize) -> &str {
    text.char_indices().nth(max).map_or(text, |(i, _)| &text[..i])
}

/// `text` on one line: every run of white space becomes one space.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Typographic quotes and spaces as their plain forms.
pub(crate) fn plain_punctuation(text: &str) -> String {
    text.replace(['\u{2019}', '\u{2018}'], "'").replace(['\u{202f}', '\u{a0}'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_counts_characters() {
        assert_eq!(clip("añb", 2), "añ");
        assert_eq!(clip("ab", 5), "ab");
        assert_eq!(one_line(" a \n b\tc "), "a b c");
    }
}
