use std::time::Duration;

use carrier_core::{Error, Object, Result, Value};
use carrier_net::jws::{self, Jws, VerifyingKey};
use chrono::Utc;

use super::refused;
use crate::cache::ExpiringMap;

const TYP: &str = "carrier-proof+jwt";

/// The RFC 7638 thumbprint of a public P-256 key.
pub fn jwk_thumbprint(jwk: &Object) -> Result<String> {
    let jwk = normalize_public_jwk(jwk)?;
    let member = |name: &str| jwk.get(name).cloned().unwrap_or_default();
    // Members in lexical order, no spaces; the values are base64url or fixed.
    let canonical =
        format!(r#"{{"crv":{},"kty":{},"x":{},"y":{}}}"#, member("crv"), member("kty"), member("x"), member("y"));
    Ok(jws::encode(jws::sha256(canonical)))
}

/// The four public members of a P-256 JWK. Anything else is refused, a key
/// with private material above all.
pub fn normalize_public_jwk(jwk: &Object) -> Result<Object> {
    let invalid = |why: &str| Error::Invalid(format!("device key {why}"));
    let is = |name: &str, value: &str| jwk.get(name).and_then(Value::as_str) == Some(value);
    if !is("kty", "EC") || !is("crv", "P-256") {
        return Err(invalid("must be an EC P-256 public JWK"));
    }
    if jwk.contains_key("d") {
        return Err(invalid("must not contain private material"));
    }
    if VerifyingKey::from_jwk(jwk).is_none() {
        return Err(invalid("is incomplete or malformed"));
    }
    let members = ["kty", "crv", "x", "y"];
    Ok(members.iter().filter_map(|m| Some(((*m).to_owned(), jwk.get(*m)?.clone()))).collect())
}

/// What a proof must be about.
#[derive(Debug, Clone, Copy)]
pub struct SignedRequest<'a> {
    /// The bearer token sent along.
    pub token: &'a str,
    pub method: &'a str,
    pub url: &'a str,
}

/// Verifies DPoP-style request proofs: an ES256 JWS with the public key in its
/// header over method, URL, time, a nonce and the hash of the bearer token.
pub struct ProofVerifier {
    max_age: Duration,
    seen: ExpiringMap<String, ()>,
}

fn without_query(url: &str) -> &str {
    url.split('?').next().unwrap_or_default().trim_end_matches('/')
}

impl ProofVerifier {
    pub fn new(max_age: Duration) -> Self {
        Self { max_age, seen: ExpiringMap::new(50_000) }
    }

    /// The thumbprint of the key that signed `proof`; `trusted` says whether
    /// it is an expected one. A proof is accepted once.
    pub fn verify(&self, proof: &str, request: &SignedRequest<'_>, trusted: impl Fn(&str) -> bool) -> Result<String> {
        let proof = Jws::parse(proof).ok_or_else(|| refused("malformed proof"))?;
        if proof.header_str("typ") != Some(TYP) || proof.header_str("alg") != Some("ES256") {
            return Err(refused("proof must be an ES256 carrier-proof+jwt"));
        }
        let jwk = proof.header.get("jwk").and_then(Value::as_object).cloned().unwrap_or_default();
        let thumbprint = jwk_thumbprint(&jwk).map_err(|e| refused(e.to_string()))?;
        if !trusted(&thumbprint) {
            return Err(refused("proof key is not the one this grant is bound to"));
        }
        let key = VerifyingKey::from_jwk(&jwk).ok_or_else(|| refused("malformed proof key"))?;
        let claims = proof.verify(&key).ok_or_else(|| refused("bad proof signature"))?;

        let text = |name: &str| claims.get(name).and_then(Value::as_str).unwrap_or_default();
        let age = claims.get("iat").and_then(Value::as_f64).map(|iat| (Utc::now().timestamp() as f64 - iat).abs());
        if age.is_none_or(|age| age > self.max_age.as_secs_f64()) {
            return Err(refused("stale proof"));
        }
        if !text("htm").eq_ignore_ascii_case(request.method) {
            return Err(refused("proof is for another method"));
        }
        if without_query(text("htu")) != without_query(request.url) {
            return Err(refused("proof is for another URL"));
        }
        if text("ath") != jws::encode(jws::sha256(request.token)) {
            return Err(refused("proof is for another grant"));
        }
        let nonce = text("jti");
        // Per key, so that one machine cannot use up another's nonces.
        let seen = format!("{thumbprint}:{nonce}");
        // From `iat - max_age` to `iat + max_age`, in whole seconds.
        let fresh = self.max_age * 2 + Duration::from_secs(2);
        if nonce.is_empty() || self.seen.get_or_insert(seen, (), fresh).is_some() {
            return Err(refused("proof replayed"));
        }
        Ok(thumbprint)
    }
}
