//! RSA keys for tests, made when first used so that none is ever committed.
//! Enabled for other crates' tests by the `test-server` feature.

use std::sync::OnceLock;

use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der};
use aws_lc_rs::rsa::{KeyPair, KeySize};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{json, Value};
use ring::signature::{KeyPair as _, RsaKeyPair, RsaPublicKeyComponents};

use crate::jws;

/// A private key and its public half.
pub struct RsaKey {
    /// PKCS#8.
    pub pem: String,
    n: String,
    e: String,
}

impl RsaKey {
    /// The public half as an entry of a JWKS.
    pub fn jwk(&self, kid: &str) -> Value {
        json!({"kty": "RSA", "use": "sig", "kid": kid, "n": self.n, "e": self.e})
    }
}

/// The key of this test process; a 2048-bit one.
#[allow(clippy::expect_used)]
pub fn rsa() -> &'static RsaKey {
    static KEY: OnceLock<RsaKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let key = KeyPair::generate(KeySize::Rsa2048).expect("generate an RSA key");
        let der: Pkcs8V1Der<'_> = key.as_der().expect("encode the key");
        let public = RsaKeyPair::from_pkcs8(der.as_ref()).expect("read the key back");
        let public = RsaPublicKeyComponents::<Vec<u8>>::from(public.public_key());
        // Split, or secret scanners take this line for a key.
        let label = "PRIVATE KEY";
        let pem = format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", STANDARD.encode(der.as_ref()));
        RsaKey { pem, n: jws::encode(public.n), e: jws::encode(public.e) }
    })
}
