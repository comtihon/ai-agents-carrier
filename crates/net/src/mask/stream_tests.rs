use super::*;

const PLAIN: &str = "unit-test-0123456789abcdef";
const SPACED: &str = "correct horse battery staple";
const LONGER: &str = "unit-test-0123456789abcdef and more";
const UNICODE: &str = "pässwörd→日本語の秘密";

fn loaded() -> SecretMasker {
    let masker = SecretMasker::default();
    masker.load_env([("A_TOKEN", PLAIN), ("B_PASSWORD", SPACED), ("C_KEY", LONGER), ("D_SECRET", UNICODE)]);
    masker
}

fn joined<'a>(masker: &SecretMasker, pieces: impl IntoIterator<Item = &'a str>) -> String {
    let mut stream = masker.stream();
    let mut out: String = pieces.into_iter().map(|piece| stream.push(piece)).collect();
    out += &stream.finish();
    out
}

/// `text` cut where `cut` says so, at character boundaries.
fn pieces(text: &str, mut cut: impl FnMut(usize) -> bool) -> Vec<&str> {
    let (mut pieces, mut from) = (Vec::new(), 0);
    for (at, _) in text.char_indices().skip(1) {
        if cut(at) {
            pieces.push(&text[from..at]);
            from = at;
        }
    }
    pieces.push(&text[from..]);
    pieces
}

/// A generator that needs no crate and always gives the same numbers.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(limit).unwrap()).unwrap()
    }
}

fn fragments() -> Vec<String> {
    // Assembled here, so that secret scanners do not take the source for a key.
    let [begin, end] = ["BEGIN", "END"].map(|edge| format!("-----{edge} RSA PRIVATE KEY-----"));
    let key = format!("{begin}\nMIIabc/+=\nx yz\n{end}");
    let encoded = "correct%20horse%20battery%20staple";
    let own = [
        PLAIN,
        SPACED,
        LONGER,
        UNICODE,
        encoded,
        &key,
        &PLAIN[..14],
        &SPACED[..15],
        &UNICODE[..9],
        "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
        "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123",
        "task-0123456789abcdef0123456789abcdef0123",
        "AKIAIOSFODNN7EXAMPLE",
        "ya29.c.b0AXv0zTPabcdefghijklmnopq",
        "sk-",
        "gh",
        "1//",
        "-----",
        "-----BEGIN CERTIFICATE-----",
        "-----END RSA PRIVATE KEY-----",
        "https://m/x?key=abc&z=1",
        "?",
        "&",
        "&amp;",
        "%26",
        "%",
        "token=",
        "key",
        "=",
        "x\\",
        "postgres://bob:hunter2@db/x",
        "http://",
        "bob:",
        "@",
        ":",
        "/",
        r#""access_token": "a\"b c""#,
        r#""ID_TOKEN""#,
        r#""refresh_token" : ""#,
        "\"",
        "\\",
        " ",
        "\n",
        ", ",
        "The answer",
        "is 42.",
        "über",
        "日本語、",
        "é",
        "a",
        "1",
        "_",
        "****",
    ];
    own.map(str::to_owned).into()
}

/// Whatever the text and wherever it is cut.
#[test]
fn cutting_a_text_changes_nothing() {
    let (masker, fragments, mut numbers) = (loaded(), fragments(), Numbers(0xabcdef12345));
    // The two forms a broken-off text is masked in although the whole is not.
    let field = Regex::new(r#"(?i)"(?:access|id|refresh)_token"\s*:\s*"(?:(?:[^"\\]|\\.)+\\?|\\)$"#).unwrap();
    let broken_off = |text: &str| {
        let key = text.rfind("-----BEGIN RSA").is_some_and(|at| !text[at..].contains("-----END RSA PRIVATE KEY-----"));
        key || field.is_match(text)
    };
    let mut compared = 0;
    for _ in 0..2000 {
        let text: String = (0..=numbers.below(7)).map(|_| fragments[numbers.below(fragments.len())].as_str()).collect();
        let step = 1 + numbers.below(12);
        let whole = masker.mask_text(&text);
        let single = joined(&masker, pieces(&text, |_| true));
        assert_eq!(joined(&masker, pieces(&text, |_| numbers.below(step) == 0)), single, "{text:?}");
        assert_eq!(joined(&masker, [text.as_str()]), single, "{text:?}");
        if !broken_off(&text) {
            assert_eq!(single, whole, "{text:?}");
            compared += 1;
        }
    }
    assert!(compared > 1500, "{compared}");
}

#[test]
fn secrets_are_masked_at_every_cut() {
    let masker = loaded();
    let key = fragments().remove(5);
    for secret in [PLAIN, SPACED, LONGER, UNICODE, &key, r#""access_token": "a\"b c""#, "https://m/x?key=abc"] {
        for text in [format!("so: {secret}"), format!("{secret} – {secret}."), format!("日本{secret}")] {
            let whole = masker.mask_text(&text);
            assert_ne!(whole, text);
            for (at, _) in text.char_indices() {
                assert_eq!(joined(&masker, [&text[..at], &text[at..]]), whole, "{at} in {text:?}");
            }
        }
    }
}

#[test]
fn ordinary_text_flows() {
    let masker = loaded();
    let mut stream = masker.stream();
    assert_eq!(stream.push("The answer is "), "The answer is ");
    // The word may go on, and be the user of a URL or a credential.
    assert_eq!(stream.push("forty"), "");
    assert_eq!(stream.push("-two. Now"), "forty-two. ");
    assert_eq!(stream.push(" 答えは、"), "Now 答えは、");
    assert_eq!(stream.finish(), "");
}

/// What a client that went away, or an error of the provider, leaves.
#[test]
fn a_broken_off_credential_is_masked() {
    let masker = loaded();
    for (text, expected) in [
        ("a -----BEGIN PRIVATE KEY-----\nMIIabc", "a [REDACTED]"),
        (r#"{"id_token": "abc"#, r#"{"id_token": "[REDACTED]"#),
        ("see ?token=abc", "see ?token=[REDACTED]"),
        ("ghp_0123456789abcdefghijklmnopqrstuvwxyz", "[REDACTED]"),
    ] {
        assert_eq!(joined(&masker, pieces(text, |_| true)), expected);
    }
}

#[test]
fn nothing_is_held_without_limit() {
    let masker = loaded();
    let long = "Ab1".repeat(10_000);
    let cases = [
        (format!("x -----BEGIN PRIVATE KEY-----\n{long}\n-----END PRIVATE KEY----- y"), "x [REDACTED] y".to_owned()),
        (format!(r#"{{"id_token": "{long}\"{long}", "b": 1}}"#), r#"{"id_token": "[REDACTED]", "b": 1}"#.into()),
        (format!("?token={long}&b=1"), "?token=[REDACTED]&b=1".into()),
        (format!("pg://bob:{long}@db "), "pg://bob:[REDACTED]@db ".into()),
        (format!("key ghp_{long} end"), "key [REDACTED] end".into()),
        (format!("{long} end"), format!("{long} end")),
        (format!("{long}.ghp_{long} end"), format!("{long}.[REDACTED] end")),
    ];
    for (text, expected) in cases {
        assert_eq!(masker.mask_text(&text), expected);
        let mut stream = masker.stream();
        let mut out = String::new();
        for piece in pieces(&text, |at| at % 97 == 0) {
            out += &stream.push(piece);
            assert!(stream.held() <= 5 * 8192 + 97);
        }
        out += &stream.finish();
        assert!(out == expected, "{} bytes: {}", out.len(), &out[..out.len().min(80)]);
    }
}
