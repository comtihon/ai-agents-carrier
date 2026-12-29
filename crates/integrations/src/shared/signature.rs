//! Webhook signatures: HMAC-SHA256 as hex, compared in constant time.

use carrier_net::jws;

/// How far a signed timestamp may be off.
pub const MAX_AGE_SECONDS: i64 = 300;

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
        // Writing to a string cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u32> = text.chars().map(|c| c.to_digit(16)).collect::<Option<_>>()?;
    let pairs = digits.chunks(2).map(|pair| match pair {
        [high, low] => u8::try_from(high * 16 + low).ok(),
        _ => None,
    });
    pairs.collect()
}

/// Hex HMAC-SHA256 of `body`.
pub fn sign(secret: &str, body: &[u8]) -> String {
    hex(&jws::hmac_sha256(secret.as_bytes(), body))
}

/// Whether `signature` (hex, bare or after `sha256=`) signs `body`. Another
/// algorithm, an empty secret or an empty signature is refused.
pub fn valid(secret: &str, body: &[u8], signature: &str) -> bool {
    let signature = signature.trim();
    let digest = match signature.split_once('=') {
        Some((algorithm, digest)) if algorithm.trim().eq_ignore_ascii_case("sha256") => digest.trim(),
        Some(_) => return false,
        None => signature,
    };
    !secret.is_empty() && unhex(digest).is_some_and(|tag| jws::hmac_sha256_matches(secret.as_bytes(), body, &tag))
}

/// Compare two secrets in constant time.
pub fn same_secret(left: &str, right: &str) -> bool {
    const KEY: &[u8] = b"carrier-compare";
    jws::hmac_sha256_matches(KEY, left.as_bytes(), &jws::hmac_sha256(KEY, right.as_bytes()))
}

/// Whether an `Authorization` header carries `token`. The `Bearer ` prefix is
/// optional: some senders put the bare token there.
pub fn valid_bearer(header: Option<&str>, token: &str) -> bool {
    let given = header.unwrap_or_default();
    let given = given.strip_prefix("Bearer ").unwrap_or(given).trim();
    !token.is_empty() && !given.is_empty() && same_secret(given, token)
}

/// Whether the Unix time in `timestamp` is within [`MAX_AGE_SECONDS`] of `now`.
pub fn is_recent(timestamp: &str, now: i64) -> bool {
    let sent = timestamp.trim().parse::<f64>().ok().filter(|t| t.is_finite());
    sent.is_some_and(|sent| (now as f64 - sent).abs() <= MAX_AGE_SECONDS as f64)
}

/// A stable name for a call that may be repeated: `carrier-` and 40 hex digits.
pub fn idempotency_key(parts: &[&str]) -> String {
    let digest = hex(&jws::sha256(parts.join("|")));
    format!("carrier-{}", &digest[..40])
}

/// `payload.signature`, both base64url: a value the browser carries for us.
pub fn seal_claims(key: &[u8], claims: &carrier_core::Value) -> String {
    let payload = jws::encode(claims.to_string());
    let tag = jws::encode(jws::hmac_sha256(key, payload.as_bytes()));
    format!("{payload}.{tag}")
}

/// The claims of [`seal_claims`], if `key` signed them.
pub fn open_claims(key: &[u8], sealed: &str) -> Option<carrier_core::Object> {
    let (payload, tag) = sealed.split_once('.')?;
    if !jws::hmac_sha256_matches(key, payload.as_bytes(), &jws::decode(tag)?) {
        return None;
    }
    serde_json::from_slice(&jws::decode(payload)?).ok()
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn signatures() {
        let good = sign("key", b"body");
        for (secret, signature, expected) in [
            ("key", good.clone(), true),
            ("key", format!(" sha256={} ", good.to_uppercase()), true),
            ("key", format!("sha1={good}"), false),
            ("other", good.clone(), false),
            ("", good.clone(), false),
            ("key", String::new(), false),
            ("key", good[1..].to_owned(), false),
            ("key", "zz".repeat(32), false),
        ] {
            assert_eq!(valid(secret, b"body", &signature), expected, "{secret} {signature}");
        }
        assert!(!valid("key", b"other body", &good));
    }

    #[test]
    fn known_digest() {
        // RFC 4231, test case 2.
        assert_eq!(
            sign("Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn bearer_prefix_is_optional() {
        for (header, expected) in
            [(Some("Bearer t"), true), (Some("t"), true), (Some("Bearer x"), false), (Some(""), false), (None, false)]
        {
            assert_eq!(valid_bearer(header, "t"), expected, "{header:?}");
        }
        assert!(!valid_bearer(Some("Bearer "), ""));
    }

    #[test]
    fn timestamps_expire_both_ways() {
        for (sent, expected) in [("1000", true), ("700", true), ("699", false), ("1301", false), ("x", false)] {
            assert_eq!(is_recent(sent, 1000), expected, "{sent}");
        }
    }

    #[test]
    fn sealed_claims_cannot_be_changed() {
        let sealed = seal_claims(b"k", &json!({"n": "x"}));
        assert_eq!(open_claims(b"k", &sealed).unwrap()["n"], "x");
        assert!(open_claims(b"other", &sealed).is_none());
        assert!(open_claims(b"k", &format!("{sealed}x")).is_none());
        assert!(open_claims(b"k", "nonsense").is_none());
    }
}
