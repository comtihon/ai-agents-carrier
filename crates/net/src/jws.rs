//! JSON Web Signatures in compact form: encoding, signing and signature checks.
//!
//! Only the mechanics live here, on `ring`'s primitives. Which algorithm, key
//! and claims a token must have is decided by its verifier; [`Jws::verify`]
//! takes the key and derives the algorithm from it, so a token cannot choose
//! how it is checked.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use carrier_core::{Error, Object, Result, Value};
use ring::signature::{self, RsaKeyPair, RsaPublicKeyComponents, UnparsedPublicKey};
use ring::{digest, hmac, rand};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    HS256,
    RS256,
    RS384,
    RS512,
    ES256,
}

impl Algorithm {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "HS256" => Self::HS256,
            "RS256" => Self::RS256,
            "RS384" => Self::RS384,
            "RS512" => Self::RS512,
            "ES256" => Self::ES256,
            _ => return None,
        })
    }
}

pub fn encode(data: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Decode base64url. Padding is accepted, as Python writers may add it.
pub fn decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

pub fn sha256(data: impl AsRef<[u8]>) -> Vec<u8> {
    digest::digest(&digest::SHA256, data.as_ref()).as_ref().to_vec()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data).as_ref().to_vec()
}

/// Constant-time check of an HMAC-SHA256.
pub fn hmac_sha256_matches(key: &[u8], data: &[u8], tag: &[u8]) -> bool {
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, key), data, tag).is_ok()
}

/// `<header>.<claims>`, the bytes a signature covers.
pub fn signing_input(header: &Value, claims: &Value) -> String {
    format!("{}.{}", encode(header.to_string()), encode(claims.to_string()))
}

/// Append a signature made elsewhere (Cloud KMS) to a [`signing_input`].
pub fn attach(signing_input: &str, signature: &[u8]) -> String {
    format!("{signing_input}.{}", encode(signature))
}

/// An RSA private key that signs RS256.
pub struct RsaSigner(RsaKeyPair);

impl std::fmt::Debug for RsaSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RsaSigner(..)")
    }
}

impl RsaSigner {
    /// A PKCS#1 or PKCS#8 PEM. Literal `\n` escapes are accepted: secrets
    /// often arrive as one line. The error never quotes the key.
    pub fn from_pem(pem: &str) -> Result<Self> {
        let invalid = |why: &dyn std::fmt::Display| Error::Invalid(format!("not a valid PEM RSA private key: {why}"));
        let pem = pem.replace("\\n", "\n");
        let pair = match PrivateKeyDer::from_pem_slice(pem.trim().as_bytes()) {
            Ok(PrivateKeyDer::Pkcs1(der)) => RsaKeyPair::from_der(der.secret_pkcs1_der()),
            Ok(PrivateKeyDer::Pkcs8(der)) => RsaKeyPair::from_pkcs8(der.secret_pkcs8_der()),
            Ok(_) => return Err(invalid(&"unsupported key format")),
            Err(_) => return Err(invalid(&"no private key block found")),
        };
        pair.map(Self).map_err(|e| invalid(&e))
    }

    /// A signed token. `header` gets `alg`; add `kid` or `typ` yourself.
    pub fn sign(&self, mut header: Object, claims: &Value) -> Result<String> {
        header.insert("alg".into(), "RS256".into());
        let input = signing_input(&Value::Object(header), claims);
        let signature = self.sign_bytes(input.as_bytes())?;
        Ok(attach(&input, &signature))
    }

    /// The bare RS256 signature (PKCS#1 v1.5 with SHA-256) of `message`.
    pub fn sign_bytes(&self, message: &[u8]) -> Result<Vec<u8>> {
        let mut signature = vec![0; self.0.public().modulus_len()];
        self.0
            .sign(&signature::RSA_PKCS1_SHA256, &rand::SystemRandom::new(), message, &mut signature)
            .map_err(|_| Error::internal("RSA signing failed"))?;
        Ok(signature)
    }
}

/// A key that checks signatures.
#[derive(Debug, Clone)]
pub enum VerifyingKey {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// Uncompressed point: `04 || x || y`.
    P256(Vec<u8>),
    /// A shared secret.
    Hmac(Secret),
}

/// Key bytes that `Debug` does not print.
#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

/// DER of a P-256 public key up to the point.
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce,
    0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

impl VerifyingKey {
    pub fn hmac(key: &str) -> Self {
        Self::Hmac(Secret(key.as_bytes().to_vec()))
    }

    /// A public RSA or P-256 JWK; `None` for any other or a malformed one.
    pub fn from_jwk(jwk: &Object) -> Option<Self> {
        let text = |name: &str| jwk.get(name).and_then(Value::as_str);
        let bytes = |name: &str| text(name).and_then(decode);
        match text("kty")? {
            "RSA" => Some(Self::Rsa { n: bytes("n")?, e: bytes("e")? }),
            "EC" if text("crv") == Some("P-256") => {
                let (x, y) = (bytes("x")?, bytes("y")?);
                (x.len() == 32 && y.len() == 32).then(|| Self::P256([&[4], x.as_slice(), &y].concat()))
            }
            _ => None,
        }
    }

    /// A P-256 public key in PEM, as Cloud KMS returns it.
    pub fn p256_from_pem(pem: &str) -> Option<Self> {
        let der = SubjectPublicKeyInfoDer::from_pem_slice(pem.as_bytes()).ok()?;
        let point = der.as_ref().strip_prefix(&P256_SPKI_PREFIX)?;
        (point.len() == 65 && point[0] == 4).then(|| Self::P256(point.to_vec()))
    }

    fn accepts(&self, algorithm: Algorithm) -> bool {
        match self {
            Self::Hmac(_) => algorithm == Algorithm::HS256,
            Self::P256(_) => algorithm == Algorithm::ES256,
            Self::Rsa { .. } => matches!(algorithm, Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512),
        }
    }
}

/// A parsed token whose signature has **not** been checked until
/// [`Self::verify`] says so.
#[derive(Debug, Clone)]
pub struct Jws<'a> {
    pub header: Object,
    signed: &'a str,
    signature: Vec<u8>,
    claims: Object,
}

impl<'a> Jws<'a> {
    /// `None` when `token` is not three base64url parts around JSON objects.
    pub fn parse(token: &'a str) -> Option<Self> {
        let (signed, signature) = token.rsplit_once('.')?;
        let (header, claims) = signed.split_once('.')?;
        if claims.contains('.') {
            return None;
        }
        let object = |part: &str| serde_json::from_slice::<Object>(&decode(part)?).ok();
        Some(Self { header: object(header)?, claims: object(claims)?, signature: decode(signature)?, signed })
    }

    pub fn header_str(&self, name: &str) -> Option<&str> {
        self.header.get(name).and_then(Value::as_str)
    }

    /// `alg` of the header, if this module knows it.
    pub fn algorithm(&self) -> Option<Algorithm> {
        self.header_str("alg").and_then(Algorithm::parse)
    }

    /// The claims, if `key` made the signature with an algorithm of its own
    /// kind. Expiry and every other claim are the caller's to check. A token
    /// with critical extensions is refused: none is understood here.
    pub fn verify(self, key: &VerifyingKey) -> Option<Object> {
        let algorithm = self.algorithm().filter(|a| key.accepts(*a))?;
        if self.header.contains_key("crit") {
            return None;
        }
        let message = self.signed.as_bytes();
        let valid = match key {
            VerifyingKey::Hmac(secret) => hmac_sha256_matches(&secret.0, message, &self.signature),
            VerifyingKey::P256(point) => UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                .verify(message, &self.signature)
                .is_ok(),
            VerifyingKey::Rsa { n, e } => {
                let parameters = match algorithm {
                    Algorithm::RS384 => &signature::RSA_PKCS1_2048_8192_SHA384,
                    Algorithm::RS512 => &signature::RSA_PKCS1_2048_8192_SHA512,
                    _ => &signature::RSA_PKCS1_2048_8192_SHA256,
                };
                RsaPublicKeyComponents { n, e }.verify(parameters, message, &self.signature).is_ok()
            }
        };
        valid.then_some(self.claims)
    }

    /// Claims of a token whose signature nobody checks: only for reading the
    /// expiry of a token carrier itself was just issued.
    pub fn unverified_claims(self) -> Object {
        self.claims
    }
}

/// Convert an ASN.1 DER ECDSA signature (what Cloud KMS returns) to the fixed
/// 64-byte form a JWS carries.
pub fn p256_der_to_fixed(der: &[u8]) -> Option<[u8; 64]> {
    fn integer(data: &[u8]) -> Option<(&[u8], &[u8])> {
        let [2, len, rest @ ..] = data else { return None };
        let (value, rest) = rest.split_at_checked(usize::from(*len))?;
        let value = &value[value.iter().take_while(|b| **b == 0).count()..];
        (value.len() <= 32).then_some((value, rest))
    }
    let [0x30, len, body @ ..] = der else { return None };
    if usize::from(*len) != body.len() {
        return None;
    }
    let (r, rest) = integer(body)?;
    let (s, rest) = integer(rest)?;
    let mut fixed = [0; 64];
    fixed[32 - r.len()..32].copy_from_slice(r);
    fixed[64 - s.len()..].copy_from_slice(s);
    rest.is_empty().then_some(fixed)
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P256_SHA256_FIXED_SIGNING};

    use super::*;

    // Written by PyJWT: jwt.encode({"sub":"u1"}, "k"*32, "HS256").
    const PYJWT_HS256: &str =
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1MSJ9.YbohuW633Q2say81dymLME1jox2ie08HA5YHPynLPes";

    fn ec_key() -> (Vec<u8>, VerifyingKey) {
        let rng = rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        (pkcs8.as_ref().to_vec(), VerifyingKey::P256(pair.public_key().as_ref().to_vec()))
    }

    #[test]
    fn verifies_a_pyjwt_token() {
        let key = VerifyingKey::hmac(&"k".repeat(32));
        let claims = Jws::parse(PYJWT_HS256).unwrap().verify(&key).unwrap();
        assert_eq!(Value::Object(claims), json!({"sub": "u1"}));
        assert!(Jws::parse(PYJWT_HS256).unwrap().verify(&VerifyingKey::hmac("other")).is_none());
    }

    #[test]
    fn the_key_decides_the_algorithm() {
        let (_, public) = ec_key();
        let VerifyingKey::P256(point) = &public else { unreachable!() };
        // The public key used as an HMAC secret, and no signature at all.
        let input = signing_input(&json!({"alg": "HS256"}), &json!({"sub": "admin"}));
        let confused = attach(&input, &hmac_sha256(point, input.as_bytes()));
        assert!(Jws::parse(&confused).unwrap().verify(&public).is_none());
        let none = attach(&signing_input(&json!({"alg": "none"}), &json!({"sub": "admin"})), b"");
        assert!(Jws::parse(&none).unwrap().verify(&public).is_none());
    }

    #[test]
    fn converts_kms_signatures() {
        let (pkcs8, public) = ec_key();
        let rng = rand::SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8, &rng).unwrap();
        // Enough rounds to meet integers with leading zeros and sign bytes.
        for i in 0..64 {
            let input = signing_input(&json!({"alg": "ES256"}), &json!({"i": i}));
            let der = pair.sign(&rng, input.as_bytes()).unwrap();
            let token = attach(&input, &p256_der_to_fixed(der.as_ref()).unwrap());
            assert!(Jws::parse(&token).unwrap().verify(&public).is_some());
        }
        assert!(p256_der_to_fixed(b"").is_none());
        assert!(p256_der_to_fixed(&[0x30, 2, 2, 9]).is_none());
    }

    #[test]
    fn refuses_malformed_tokens() {
        for token in ["", "a", "a.b", "a.b.c", "e30.e30", "e30.e30.e30.e30", "W10.e30.AA", "é.e30.AA"] {
            assert!(Jws::parse(token).is_none(), "{token}");
        }
        let input = signing_input(&json!({"alg": "HS256", "crit": ["b64"]}), &json!({}));
        let token = attach(&input, &hmac_sha256(b"k", input.as_bytes()));
        assert!(Jws::parse(&token).unwrap().verify(&VerifyingKey::hmac("k")).is_none());
    }

    #[test]
    fn private_key_errors_do_not_quote_the_key() {
        for pem in ["", "garbage-secret", "-----BEGIN PRIVATE KEY-----\ngarbage\n-----END PRIVATE KEY-----"] {
            let error = RsaSigner::from_pem(pem).unwrap_err().to_string();
            assert!(error.starts_with("not a valid PEM RSA private key") && !error.contains("garbage"), "{error}");
        }
    }
}
