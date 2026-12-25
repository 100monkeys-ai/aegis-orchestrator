// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How a secret's new value travels from a person's browser to the
//! orchestrator: encrypted to a key only the orchestrator holds, so what
//! relays the call does not hold the value (AEGIS ADR-166, clause 17). A
//! relay that is taken over could hand the browser a key of its own.
//!
//! HPKE (RFC 9180), base mode, DHKEM(P-256, HKDF-SHA256), HKDF-SHA256 and
//! AES-256-GCM: the suite of ADR-166 R6, which every browser's WebCrypto can
//! run. Zaru Web's half is its `lib/vault/seal-value.ts`; [`INFO`] and the
//! associated data must be the same on both sides.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use sha2::{Digest, Sha256};
use tokio_rustls::rustls::crypto::aws_lc_rs::hpke::DH_KEM_P256_HKDF_SHA256_AES_256;
use tokio_rustls::rustls::crypto::hpke::{EncapsulatedSecret, Hpke, HpkePrivateKey, HpkePublicKey};

use crate::domain::secrets::{SensitiveBytes, SensitiveString};

/// HPKE's `info`: what the encryption is for.
pub const INFO: &[u8] = b"aegis secret submission v1";

/// Why a value could not be encrypted or opened; it never says more, so it
/// is no oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// A key pair values are encrypted to.
pub struct KeyPair {
    /// The public key: an uncompressed P-256 point, in base64.
    pub public_key: String,
    pub private_key: SensitiveBytes,
}

/// An encrypted value: HPKE's encapsulated key and its ciphertext, base64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub enc: String,
    pub ciphertext: String,
}

/// A new key pair.
pub fn generate() -> Result<KeyPair, Unreadable> {
    let (public, private) = DH_KEM_P256_HKDF_SHA256_AES_256
        .generate_key_pair()
        .map_err(|_| Unreadable)?;
    Ok(KeyPair {
        public_key: STANDARD.encode(&public.0),
        private_key: SensitiveBytes::new(private.secret_bytes().to_vec()),
    })
}

/// A public key's short name, to tell one key from another.
pub fn key_id(public_key: &str) -> String {
    hex::encode(&Sha256::digest(public_key.as_bytes())[..8])
}

/// Encrypts `value` to `public_key`, bound to `aad`.
pub fn seal(public_key: &str, aad: &[u8], value: &str) -> Result<Sealed, Unreadable> {
    let public = HpkePublicKey(STANDARD.decode(public_key).map_err(|_| Unreadable)?);
    let (enc, ciphertext) = DH_KEM_P256_HKDF_SHA256_AES_256
        .seal(INFO, aad, value.as_bytes(), &public)
        .map_err(|_| Unreadable)?;
    Ok(Sealed {
        enc: STANDARD.encode(&enc.0),
        ciphertext: STANDARD.encode(&ciphertext),
    })
}

/// Opens a value encrypted to the public half of `private_key`. One that was
/// changed, or bound to another `aad`, is unreadable.
pub fn open(
    private_key: &SensitiveBytes,
    aad: &[u8],
    sealed: &Sealed,
) -> Result<SensitiveString, Unreadable> {
    let enc = EncapsulatedSecret(STANDARD.decode(&sealed.enc).map_err(|_| Unreadable)?);
    let ciphertext = STANDARD
        .decode(&sealed.ciphertext)
        .map_err(|_| Unreadable)?;
    let private = HpkePrivateKey::from(private_key.expose().to_vec());
    let value = DH_KEM_P256_HKDF_SHA256_AES_256
        .open(&enc, INFO, aad, &ciphertext, &private)
        .map_err(|_| Unreadable)?;
    String::from_utf8(value)
        .map(SensitiveString::new)
        .map_err(|_| Unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_opens_only_with_its_key_and_what_it_was_bound_to() {
        let (key, other) = (generate().unwrap(), generate().unwrap());
        let sealed = seal(&key.public_key, b"here", "v\u{e9}rit\u{e9}").unwrap();
        let opened = open(&key.private_key, b"here", &sealed).unwrap();
        assert_eq!(opened.expose(), "v\u{e9}rit\u{e9}");
        assert!(open(&key.private_key, b"there", &sealed).is_err());
        assert!(open(&other.private_key, b"here", &sealed).is_err());
    }

    /// Two encryptions of one value differ, so neither shows they are equal.
    #[test]
    fn one_value_is_never_encrypted_the_same_twice() {
        let key = generate().unwrap();
        assert_ne!(
            seal(&key.public_key, b"", "v").unwrap(),
            seal(&key.public_key, b"", "v").unwrap()
        );
    }
}
