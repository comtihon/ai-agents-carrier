//! Encryption with a key the deployment holds itself, where there is no Cloud
//! KMS.

use std::fmt;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{Error, Result};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};

/// Encrypts small values with AES-256-GCM under a random nonce, which is stored
/// in front of the ciphertext.
#[derive(Clone)]
pub struct LocalKey(LessSafeKey);

impl fmt::Debug for LocalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalKey")
    }
}

impl LocalKey {
    /// 32 bytes as base64, as `openssl rand -base64 32` prints them. The error
    /// never has the text.
    pub fn parse(text: &str) -> Result<Self> {
        let bytes = STANDARD.decode(text.trim()).ok();
        let key = bytes.and_then(|bytes| UnboundKey::new(&AES_256_GCM, &bytes).ok());
        let invalid = || Error::Invalid("must be 32 random bytes as base64: openssl rand -base64 32".into());
        key.map(LessSafeKey::new).map(Self).ok_or_else(invalid)
    }

    /// `aad` must be given again to decrypt.
    pub fn encrypt(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new().fill(&mut nonce).map_err(|_| Error::internal("no randomness available"))?;
        let mut sealed = plaintext.to_vec();
        self.0
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad), &mut sealed)
            .map_err(|_| Error::internal("encrypting failed"))?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    /// The inverse of [`Self::encrypt`].
    pub fn decrypt(&self, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let refused = || Error::Invalid("not encrypted with this key for this purpose".into());
        let (nonce, sealed) = ciphertext.split_first_chunk::<NONCE_LEN>().ok_or_else(refused)?;
        let mut sealed = sealed.to_vec();
        let nonce = Nonce::assume_unique_for_key(*nonce);
        let plain = self.0.open_in_place(nonce, Aad::from(aad), &mut sealed).map_err(|_| refused())?;
        Ok(plain.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> LocalKey {
        LocalKey::parse(&STANDARD.encode([byte; 32])).unwrap()
    }

    #[test]
    fn only_the_same_key_and_purpose_open_a_value() {
        let sealed = key(1).encrypt(b"sk-unit-test", b"github:key").unwrap();
        assert_eq!(key(1).decrypt(&sealed, b"github:key").unwrap(), b"sk-unit-test");
        assert!(!sealed.windows(12).any(|part| part == b"sk-unit-test"));
        assert!(key(2).decrypt(&sealed, b"github:key").is_err());
        assert!(key(1).decrypt(&sealed, b"sentry:key").is_err());
        for at in [0, NONCE_LEN, sealed.len() - 1] {
            let mut damaged = sealed.clone();
            damaged[at] ^= 1;
            assert!(key(1).decrypt(&damaged, b"github:key").is_err(), "{at}");
        }
        for short in [0, NONCE_LEN - 1, NONCE_LEN, NONCE_LEN + 15] {
            assert!(key(1).decrypt(&sealed[..short], b"github:key").is_err(), "{short}");
        }
        assert_ne!(sealed, key(1).encrypt(b"sk-unit-test", b"github:key").unwrap());
    }

    #[test]
    fn a_key_has_exactly_32_bytes() {
        let good = STANDARD.encode([7; 32]);
        assert!(LocalKey::parse(&format!(" {good}\n")).is_ok());
        for bad in ["", "sk-unit-test", &STANDARD.encode([7; 16]), &STANDARD.encode([7; 33])] {
            let error = LocalKey::parse(bad).unwrap_err().to_string();
            assert!(error.contains("openssl rand -base64 32") && !error.contains("sk-unit"), "{error}");
        }
        assert_eq!(format!("{:?}", key(1)), "LocalKey");
    }
}
