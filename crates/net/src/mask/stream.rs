//! Masking of a text that arrives in pieces.
//!
//! A secret may be cut anywhere, so what could still become one is held back.
//! [`mask_text`](super::mask_text) replaces with one pattern after the other;
//! here each pattern is a [`Stage`] fed with what the one before let through.
//! Each holds back only what its own pattern may still match, which makes the
//! joined output the same as that of masking the whole text.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::shapes::{self, REDACTED};
use super::{Compiled, SecretMasker, MASK};

/// Most a stage holds back, in bytes. What gets longer is masked without
/// waiting for its end. (Known values need no limit: none is held longer than
/// it is long.)
const LIMIT: usize = 8192;
/// Enough to recognise any credential format by.
const TAIL: usize = 128;

static OPEN_JSON_FIELD: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let keys = shapes::SECRET_KEYS.join("|");
    let value = r#"(?P<head>:\s*")(?:[^"\\]|\\.)*\\?"#;
    Regex::new(&format!(r#"(?i)"(?:[a-z_]{{0,21}}|(?:{keys})"\s*(?:{value}|:\s*)?)$"#)).ok()
});
static OPEN_URL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.\-]*(?::/{0,2}|://[^/\s:@"']+(?:(?P<head>:)[^/\s@"']*)?)?$"#).ok()
});
static PEM_BEGIN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [A-Z ]*(?:-{0,4}$|PRIVATE KEY(-----))").ok());
static PEM_END: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"-----END [A-Z ]*PRIVATE KEY-----").ok());

/// Masks the pieces of one text. Has no `Debug`: it holds what may be a secret.
pub struct MaskedStream<'a> {
    masker: &'a SecretMasker,
    stages: [Stage; 5],
}

impl SecretMasker {
    /// Mask a text that arrives in pieces.
    pub fn stream(&self) -> MaskedStream<'_> {
        let stages = [Rule::Values, Rule::Params, Rule::JsonField, Rule::UrlPassword, Rule::Shape];
        MaskedStream { masker: self, stages: stages.map(Stage::new) }
    }
}

impl MaskedStream<'_> {
    /// Add the next piece. Returns what can be shown by now; often a little
    /// less than was given, sometimes nothing.
    pub fn push(&mut self, piece: &str) -> String {
        self.run(piece, false)
    }

    /// The rest, masked. The text ends here, also when it was broken off: a
    /// private key or a credential field without its end is masked, which
    /// [`mask_text`](super::mask_text) would not do.
    pub fn finish(mut self) -> String {
        self.run("", true)
    }

    /// How many bytes are held back.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.stages.iter().map(|stage| stage.text.len() - stage.from).sum()
    }

    fn run(&mut self, piece: &str, last: bool) -> String {
        let known = self.masker.compiled();
        self.stages.iter_mut().fold(piece.to_owned(), |text, stage| stage.take(&text, &known, last))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Rule {
    /// The values carrier holds.
    Values,
    /// Query parameters with a secret name.
    Params,
    /// JSON fields with a secret name.
    JsonField,
    UrlPassword,
    /// Credentials recognised by their format.
    Shape,
}

/// What is dropped because its mask is written already.
#[derive(Clone, Copy)]
enum Dropped {
    /// The value of a query parameter.
    Param,
    /// A JSON string up to its closing quote.
    JsonString {
        escaped: bool,
    },
    Password,
    Token,
    PrivateKey,
}

struct Stage {
    rule: Rule,
    /// The held text, behind the last character that was let through: the
    /// patterns look at word boundaries.
    text: String,
    /// Where the held text begins.
    from: usize,
    dropping: Option<Dropped>,
}

/// An unfinished match, which holds back everything from `start` on.
struct Open {
    start: usize,
    /// Behind what is shown even when it is a credential, if it is one so far.
    head: Option<usize>,
}

impl Stage {
    fn new(rule: Rule) -> Self {
        Self { rule, text: String::new(), from: 0, dropping: None }
    }

    fn take(&mut self, piece: &str, known: &Compiled, last: bool) -> String {
        self.text.push_str(piece);
        let mut out = String::new();
        self.drop_masked(&mut out);
        if self.dropping.is_some() {
            return out;
        }
        let mut at = self.from;
        let open = loop {
            let open = self.open(known, at);
            let found = self.find(known, at);
            match (found, open) {
                // Final: nothing that may still follow changes it.
                (Some(found), open) if last || open.as_ref().is_none_or(|open| found.start < open.start) => {
                    out.push_str(&self.text[at..found.start]);
                    out.push_str(&found.mask);
                    at = found.end;
                }
                (_, open) => break open,
            }
        };
        let end = self.text.len();
        let held = open.as_ref().map_or(end, |open| open.start);
        out.push_str(&self.text[at..held]);
        let Some(open) = open else {
            self.keep_from(end);
            return out;
        };
        if last {
            match open.head.filter(|head| *head < end && matches!(self.rule, Rule::JsonField | Rule::Shape)) {
                Some(head) => {
                    out.push_str(&self.text[held..head]);
                    out.push_str(REDACTED);
                }
                None => out.push_str(&self.text[held..]),
            }
            self.keep_from(end);
        } else if end - held > LIMIT && self.rule != Rule::Values {
            self.shorten(&open, &mut out);
        } else {
            self.keep_from(held);
        }
        out
    }

    /// Hold less than all of an unfinished match that got too long.
    fn shorten(&mut self, open: &Open, out: &mut String) {
        let (start, end) = (open.start, self.text.len());
        if let Some(head) = open.head {
            out.push_str(&self.text[start..head]);
            out.push_str(REDACTED);
            let value = self.text[head..].to_owned();
            self.dropping = Some(match self.rule {
                Rule::Params => Dropped::Param,
                Rule::JsonField => Dropped::JsonString { escaped: false },
                Rule::Shape if value.starts_with("-----BEGIN ") => Dropped::PrivateKey,
                Rule::Shape => Dropped::Token,
                _ => Dropped::Password,
            });
            self.text = value;
            self.from = 0;
            self.drop_masked(out);
            return;
        }
        if self.rule == Rule::JsonField {
            // Only white space gets this long before a value begins.
            self.text.truncate(boundary(&self.text, start + LIMIT / 2));
            self.keep_from(start);
            return;
        }
        // An ordinary long word. Its end may still be the start of something.
        let keep = boundary(&self.text, end - TAIL).max(start);
        out.push_str(&self.text[start..keep]);
        self.text.drain(..keep);
        self.from = 0;
    }

    fn keep_from(&mut self, held: usize) {
        let before = self.text[..held].chars().next_back().map_or(0, char::len_utf8);
        self.text.drain(..held - before);
        self.from = before;
    }

    /// Drop the held text as far as its mask stands for it.
    fn drop_masked(&mut self, out: &mut String) {
        let Some(dropped) = self.dropping else { return };
        let text = &self.text;
        let first = |ends: &dyn Fn(char) -> bool| text.find(ends);
        // Where the text goes on, if it does.
        let rest = match dropped {
            Dropped::Param => first(&|c| c.is_whitespace() || "&'\"#<>".contains(c)),
            Dropped::Password => first(&|c| c.is_whitespace() || "/@\"'".contains(c)),
            Dropped::Token => first(&|c| !in_token(c)),
            Dropped::JsonString { mut escaped } => {
                let quote = text.char_indices().find(|(_, c)| {
                    let ends = *c == '"' && !escaped;
                    escaped = *c == '\\' && !escaped;
                    ends
                });
                self.dropping = Some(Dropped::JsonString { escaped });
                quote.map(|(at, _)| {
                    out.push('"');
                    at + 1
                })
            }
            Dropped::PrivateKey => {
                let end = PEM_END.as_ref().and_then(|end| end.find(text)).map(|end| end.end());
                if end.is_none() {
                    // Its end may be cut, too.
                    let keep = boundary(text, text.len().saturating_sub(TAIL));
                    self.text.drain(..keep);
                    return;
                }
                end
            }
        };
        match rest {
            Some(rest) => {
                self.dropping = None;
                self.keep_from(rest);
            }
            None => self.text.clear(),
        }
    }

    /// The first match from `at` on.
    fn find(&self, known: &Compiled, at: usize) -> Option<Found> {
        let text = self.text.as_str();
        let by = |pattern: Option<&Regex>, mask: &dyn Fn(&Captures<'_>) -> String| {
            let found = pattern?.captures_at(text, at)?;
            let whole = found.get(0)?;
            Some(Found { start: whole.start(), end: whole.end(), mask: mask(&found) })
        };
        let head = |found: &Captures<'_>| found.get(1).map_or("", |head| head.as_str()).to_owned();
        match self.rule {
            Rule::Values => {
                let found = known.values.as_ref()?.find(&text[at..])?;
                Some(Found { start: at + found.start(), end: at + found.end(), mask: MASK.into() })
            }
            Rule::Params => by(known.params.as_ref(), &|found| head(found) + REDACTED),
            Rule::JsonField => by(shapes::JSON_FIELD.as_ref(), &|found| head(found) + REDACTED + "\""),
            Rule::UrlPassword => by(shapes::URL_PASSWORD.as_ref(), &|found| head(found) + REDACTED + "@"),
            Rule::Shape => by(shapes::SHAPE.as_ref(), &|_| REDACTED.into()),
        }
    }

    /// Where a match may begin, from `at` on, that needs more text to be one,
    /// or gets longer with more text.
    fn open(&self, known: &Compiled, at: usize) -> Option<Open> {
        let text = self.text.as_str();
        let by = |pattern: Option<&Regex>| {
            let found = pattern?.captures_at(text, at)?;
            Some(Open { start: found.get(0)?.start(), head: found.name("head").map(|head| head.end()) })
        };
        match self.rule {
            Rule::Values => known.unfinished(text, at).map(|start| Open { start, head: None }),
            Rule::Params => by(known.open_params.as_ref()),
            Rule::JsonField => by(OPEN_JSON_FIELD.as_ref()),
            Rule::UrlPassword => by(OPEN_URL.as_ref()),
            Rule::Shape => {
                let word = text.len() - text[at..].chars().rev().take_while(|c| in_token(*c)).count();
                let key = open_private_key(text, at);
                if let Some(key) = key.filter(|key| key.start <= word) {
                    return Some(key);
                }
                let grows = |start: usize| {
                    let found = shapes::SHAPE.as_ref()?.find_iter(&text[start..]).last()?;
                    (start + found.end() == text.len()).then_some(start + found.start())
                };
                // Of a long word only the credential at its end is one.
                let grown = if text.len() - word > LIMIT { grows(word) } else { None };
                match grown {
                    Some(start) => Some(Open { start, head: Some(start) }),
                    None => (word < text.len()).then_some(Open { start: word, head: None }),
                }
            }
        }
    }
}

struct Found {
    start: usize,
    end: usize,
    mask: String,
}

/// The characters credential formats are made of; all of them ASCII.
fn in_token(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_-./".contains(c)
}

/// The first private key from `at` on whose end is missing. It has a head once
/// its first line says that it is one.
fn open_private_key(text: &str, mut at: usize) -> Option<Open> {
    let (begin, end) = (PEM_BEGIN.as_ref()?, PEM_END.as_ref()?);
    loop {
        let found = begin.captures_at(text, at)?;
        let start = found.get(0)?;
        match end.find_at(text, start.end()) {
            Some(end) => at = end.end(),
            None => return Some(Open { start: start.start(), head: found.get(1).map(|_| start.start()) }),
        }
    }
}

/// The last character boundary up to `at`.
fn boundary(text: &str, at: usize) -> usize {
    (0..=at.min(text.len())).rev().find(|at| text.is_char_boundary(*at)).unwrap_or_default()
}

impl Compiled {
    /// Where the end of `text`, from `at` on, first agrees with the beginning
    /// of a longer known value.
    fn unfinished(&self, text: &str, at: usize) -> Option<usize> {
        let earliest = at.max(boundary(text, text.len().saturating_sub(self.longest)));
        let begins = |start: &usize| {
            let end = &text[*start..];
            let mut longer = self.needles.range::<str, _>((std::ops::Bound::Excluded(end), std::ops::Bound::Unbounded));
            longer.next().is_some_and(|value| value.starts_with(end))
        };
        (earliest..text.len()).filter(|start| text.is_char_boundary(*start)).find(begins)
    }
}

/// `names`: a pattern that matches any of them, none longer than `longest`.
pub(super) fn open_params(names: &str, longest: usize) -> Option<Regex> {
    let begin = "(?:[?&]|%26|&amp;)";
    let value = r#"[^&\s'"\#<>]*"#;
    let open =
        format!(r#"(?i)(?:(?P<head>{begin}(?:{names})=){value}|{begin}[^=&\s'"\#<>]{{0,{longest}}}|%2?|&(?:am?p?)?)$"#);
    Regex::new(&open).ok()
}
