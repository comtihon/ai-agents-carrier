use axum::response::{IntoResponse, Response};
use carrier_auth::grants::SignedGrant;
use carrier_auth::{bearer, secrets_match};
use carrier_core::model::Caller;
use carrier_net::jws;

/// Evidence that a handler without user authentication checked its request.
///
/// Only the checks below make one, and a handler of an open route can answer
/// with success only through [`Proof::admit`]: a handler that forgot to
/// authenticate does not compile.
#[derive(Debug)]
pub struct Proof(());

/// A value its service gives only to a request whose credential it checked.
pub(crate) trait Evidence {}

impl Proof {
    /// `signature` is the hex HMAC-SHA256 of `message`, with or without
    /// `sha256=` in front.
    pub fn hmac_sha256(secret: &str, message: &[u8], signature: Option<&str>) -> Option<Self> {
        let presented = signature?.trim();
        let presented = presented.strip_prefix("sha256=").unwrap_or(presented);
        let presented = unhex(presented)?;
        let genuine = !secret.is_empty() && jws::hmac_sha256_matches(secret.as_bytes(), message, &presented);
        genuine.then_some(Self(()))
    }

    /// The authorization header carries `key`, `Bearer` or not.
    pub fn key(key: &str, authorization: Option<&str>) -> Option<Self> {
        let presented = bearer(authorization).or(authorization.map(str::trim))?;
        secrets_match(presented, key).then_some(Self(()))
    }

    /// The grant was verified. Its sender is checked separately.
    pub fn grant<G: SignedGrant>(_: &G) -> Self {
        Self(())
    }

    /// Somebody `carrier-auth` recognised.
    pub fn caller(_: &Caller) -> Self {
        Self(())
    }

    /// A service that checks its requests itself answered this one.
    pub(crate) fn of(_: &impl Evidence) -> Self {
        Self(())
    }

    /// The response is meant for everyone. `why` documents that at the route.
    pub fn public(why: &'static str) -> Self {
        let _ = why;
        Self(())
    }

    pub fn admit(self, response: impl IntoResponse) -> Admitted {
        Admitted { response: response.into_response(), _proof: self }
    }
}

/// The answer to a request that authenticated itself.
#[derive(Debug)]
pub struct Admitted {
    response: Response,
    _proof: Proof,
}

impl IntoResponse for Admitted {
    fn into_response(self) -> Response {
        self.response
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_needs_the_right_secret() {
        // HMAC-SHA256("sk-unit-test-hook", "{}")
        let tag: String = jws::hmac_sha256(b"sk-unit-test-hook", b"{}").iter().map(|b| format!("{b:02x}")).collect();
        let hmac = |secret, message: &[u8], tag: &str| Proof::hmac_sha256(secret, message, Some(tag)).is_some();
        assert!(hmac("sk-unit-test-hook", b"{}", &tag));
        assert!(hmac("sk-unit-test-hook", b"{}", &format!("sha256={tag}")));
        assert!(!hmac("sk-unit-test-hook", b"{ }", &tag));
        assert!(!hmac("other", b"{}", &tag));
        assert!(!hmac("sk-unit-test-hook", b"{}", ""));
        assert!(!hmac("sk-unit-test-hook", b"{}", "sha256=äzzz"));
        assert!(Proof::hmac_sha256("sk-unit-test-hook", b"{}", None).is_none());

        for (header, key, good) in [
            (Some("Bearer k1"), "k1", true),
            (Some("k1"), "k1", true),
            (Some("Bearer k2"), "k1", false),
            (Some(""), "", false),
            (Some("Bearer "), "", false),
            (None, "k1", false),
        ] {
            assert_eq!(Proof::key(key, header).is_some(), good, "{header:?} {key:?}");
        }
    }
}
