// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: MIT
//! The service envelope and its canonical message (RFC Appendix G.2).

use std::collections::BTreeMap;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The `protocol` every envelope names.
pub const PROTOCOL: &str = "seal/v1";

/// The largest envelope a receiver reads, in bytes of its JSON. A service
/// token and an act token are each a few kilobytes.
pub const MAX_ENVELOPE_BYTES: usize = 64 * 1024;

/// I-JSON's largest exact integer, 2^53 - 1 (RFC 7493).
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// One call's envelope: who calls (the service token, bound to
/// `public_key` by its `cnf.jkt`), for whom (the run's own security token,
/// when the call is made for a run), and what it calls (`method`,
/// `path_or_rpc` and the body's digest), signed by the service's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceEnvelope {
    /// Always [`PROTOCOL`].
    pub protocol: String,
    /// The caller's service token: an RS256 JWT of header `typ`
    /// `seal-service+jwt`. Empty only on the attestation that issues it.
    pub security_token: String,
    /// The run's own SEAL security token, on a call made for a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_token: Option<String>,
    /// The caller's Ed25519 public key, 32 bytes, unpadded base64url. Its
    /// RFC 7638 thumbprint is the token's `cnf.jkt`.
    pub public_key: String,
    /// The SHA-256 of the request body's bytes as sent, lowercase hex.
    pub payload_digest: String,
    /// The HTTP method, uppercase, or `GRPC` on a gRPC call.
    pub method: String,
    /// The HTTP path with its query, or the gRPC path `/package.Service/Method`.
    pub path_or_rpc: String,
    /// When the envelope was made, in Unix seconds.
    pub timestamp: i64,
    /// Ed25519 over [`ServiceEnvelope::canonical_message`], standard base64.
    pub signature: String,
}

/// What a caller signs: the request it is about to send.
#[derive(Debug, Clone, Copy)]
pub struct SignedRequest<'a> {
    pub security_token: &'a str,
    pub act_token: Option<&'a str>,
    pub method: &'a str,
    pub path_or_rpc: &'a str,
    /// The body's bytes exactly as they go on the wire.
    pub body: &'a [u8],
}

/// Why an envelope could not be read, built or canonicalised.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("the envelope is larger than {MAX_ENVELOPE_BYTES} bytes")]
    TooLarge,
    #[error("the envelope is not valid base64url")]
    NotBase64,
    #[error("the envelope is not an envelope: {0}")]
    Malformed(String),
    #[error("the envelope's timestamp is outside I-JSON's exact integers")]
    TimestampOutOfRange,
}

/// The SHA-256 of `body`, lowercase hex: an envelope's `payload_digest`.
pub fn payload_digest(body: &[u8]) -> String {
    hex(&Sha256::digest(body))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

impl ServiceEnvelope {
    /// Sign `request` with `key` at `timestamp` (Unix seconds).
    pub fn sign(
        key: &SigningKey,
        request: SignedRequest<'_>,
        timestamp: i64,
    ) -> Result<Self, EnvelopeError> {
        let mut envelope = ServiceEnvelope {
            protocol: PROTOCOL.to_string(),
            security_token: request.security_token.to_string(),
            act_token: request.act_token.map(str::to_string),
            public_key: URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
            payload_digest: payload_digest(request.body),
            method: request.method.to_string(),
            path_or_rpc: request.path_or_rpc.to_string(),
            timestamp,
            signature: String::new(),
        };
        let message = envelope.canonical_message()?;
        envelope.signature = STANDARD.encode(key.sign(&message).to_bytes());
        Ok(envelope)
    }

    /// The bytes the signature covers: the JCS (RFC 8785) serialization of
    /// every member but `signature`, `act_token` left out when absent.
    ///
    /// Every member is a string or an integer, so sorted keys, no
    /// whitespace and JSON string escaping as RFC 8785 section 3.2.2.2
    /// states are the whole of JCS here; `serde_json` writes exactly that.
    pub fn canonical_message(&self) -> Result<Vec<u8>, EnvelopeError> {
        if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&self.timestamp) {
            return Err(EnvelopeError::TimestampOutOfRange);
        }
        let mut message: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
        message.insert("protocol", self.protocol.clone().into());
        message.insert("security_token", self.security_token.clone().into());
        if let Some(act) = &self.act_token {
            message.insert("act_token", act.clone().into());
        }
        message.insert("public_key", self.public_key.clone().into());
        message.insert("payload_digest", self.payload_digest.clone().into());
        message.insert("method", self.method.clone().into());
        message.insert("path_or_rpc", self.path_or_rpc.clone().into());
        message.insert("timestamp", self.timestamp.into());
        serde_json::to_vec(&message).map_err(|e| EnvelopeError::Malformed(e.to_string()))
    }

    /// The envelope's JSON bytes, as `seal-envelope-bin` carries them.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("an envelope of strings and an integer serializes")
    }

    /// Read an envelope from its JSON bytes.
    pub fn from_json(bytes: &[u8]) -> Result<Self, EnvelopeError> {
        if bytes.len() > MAX_ENVELOPE_BYTES {
            return Err(EnvelopeError::TooLarge);
        }
        serde_json::from_slice(bytes).map_err(|e| EnvelopeError::Malformed(e.to_string()))
    }

    /// The `Seal-Envelope` HTTP header's value: base64url of the JSON.
    pub fn to_header(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.to_json())
    }

    /// Read an envelope from a `Seal-Envelope` header's value.
    pub fn from_header(value: &str) -> Result<Self, EnvelopeError> {
        if value.len() > MAX_ENVELOPE_BYTES * 4 / 3 + 4 {
            return Err(EnvelopeError::TooLarge);
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(value.trim_end_matches('='))
            .map_err(|_| EnvelopeError::NotBase64)?;
        Self::from_json(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_is_lowercase_hex_sha256() {
        assert_eq!(
            payload_digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn an_absent_act_token_is_left_out_of_the_message_and_the_json() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let e = ServiceEnvelope::sign(
            &key,
            SignedRequest {
                security_token: "t",
                act_token: None,
                method: "GRPC",
                path_or_rpc: "/a.B/C",
                body: b"x",
            },
            1,
        )
        .unwrap();
        let message = String::from_utf8(e.canonical_message().unwrap()).unwrap();
        assert!(!message.contains("act_token"), "{message}");
        assert!(!String::from_utf8(e.to_json())
            .unwrap()
            .contains("act_token"));
        assert_eq!(ServiceEnvelope::from_header(&e.to_header()).unwrap(), e);
    }

    #[test]
    fn an_unknown_member_or_an_oversized_envelope_is_refused() {
        assert!(matches!(
            ServiceEnvelope::from_json(br#"{"protocol":"seal/v1","extra":1}"#),
            Err(EnvelopeError::Malformed(_))
        ));
        assert_eq!(
            ServiceEnvelope::from_json(&vec![b' '; MAX_ENVELOPE_BYTES + 1]),
            Err(EnvelopeError::TooLarge)
        );
    }
}
