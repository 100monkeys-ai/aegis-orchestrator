// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SEAL Envelope and JWT Claims (ADR-035 §3)
//!
//! Infrastructure implementation of the SEAL envelope format. An `SealEnvelope`
//! is the outer wrapper that every MCP message from an agent must be wrapped in
//! before the orchestrator will forward it to a tool server.
//!
//! ## Envelope Structure
//!
//! ```text
//! SealEnvelope {
//!     security_token: JWT (ContextClaims, signed by orchestrator)
//!     signature:      base64(Ed25519_sign(payload, agent_private_key))
//!     payload:        MCP JSON-RPC payload (serde_json::Value)
//! }
//! ```
//!
//! ## Verification
//!
//! `SealEnvelope` implements [`crate::domain::seal_session::EnvelopeVerifier`]:
//! - `verify_signature` decodes the signature and verifies it against `payload`
//!   using the Ed25519 public key stored in the `SealSession`.
//! - `extract_tool_name` / `extract_arguments` parse the `payload` JSON-RPC payload.
//!
//! See ADR-035 §3 (Protocol Wire Format).
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::seal_session::{EnvelopeVerifier, SealSessionError};
use crate::domain::secrets::SensitiveString;
use crate::infrastructure::seal::nonce_store::SEAL_FRESHNESS_WINDOW;

/// The outer SEAL wrapper applied to every MCP message from an agent container.
///
/// An immutable value object: once constructed the fields must not be modified
/// (the signature covers `payload` and would be invalidated by any change).
///
/// # Security
///
/// The envelope achieves **non-repudiation**: the agent cannot deny having sent
/// a particular tool call because the `signature` is an Ed25519 signature over
/// `payload` with a key that was bound during attestation. See ADR-035 §5.3.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealEnvelope {
    /// Protocol identifier and version (`"seal/v1"`).
    pub protocol: String,
    /// Signed JWT (`SecurityToken`) issued during attestation. Encodes `ContextClaims`.
    /// A bearer credential: prints redacted, serialises as the bare string.
    pub security_token: SensitiveString,
    /// Base64-encoded Ed25519 signature over the canonical message.
    pub signature: String,
    /// MCP JSON-RPC payload (method + params).
    pub payload: serde_json::Value,
    /// ISO-8601 UTC timestamp used for replay protection and canonical signing.
    pub timestamp: String,
}

/// Represents the JWT `aud` claim, which may be either a single string or an array of strings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AudienceClaim {
    Single(String),
    Multiple(Vec<String>),
}

/// JWT claims payload used in SEAL `SecurityToken`s.
///
/// The `ContextClaims` are signed by the orchestrator during attestation and
/// embedded in every `SealEnvelope.security_token`. They bind the token to a
/// specific agent execution and `SecurityContext`.
///
/// Standard JWT fields (`iss`, `aud`, `exp`, `iat`, `nbf`) follow RFC 7519.
/// Per SEAL spec §4.2.2, `sub` carries the agent UUID and `exec_id` carries
/// the execution UUID — no redundant aliases.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextClaims {
    /// JWT subject claim — the agent principal identifier (REQUIRED per SEAL spec §4.2.2).
    pub sub: String,
    /// Name of the `SecurityContext` assigned to this execution (e.g. `"research-safe"`).
    pub security_context: String,
    /// Issuer of the token (e.g. the orchestrator instance).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    /// Intended audience(s).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aud: Option<AudienceClaim>,
    /// Expiration time (Unix epoch seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exp: Option<i64>,
    /// Issued-at time (Unix epoch seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iat: Option<i64>,
    /// Not-before time (Unix epoch seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nbf: Option<i64>,
    /// JWT ID — unique nonce per token for replay detection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// Security context name (spec alias for `security_context`).
    pub scp: String,
    /// Workload/container ID.
    pub wid: String,
    /// Execution correlation identifier — binds the token to a single execution (SEAL spec §4.2.2).
    pub exec_id: String,
    /// Tenant routing identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// Optional human-readable summary of the task this execution is performing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
}

impl EnvelopeVerifier for SealEnvelope {
    fn security_token(&self) -> &SensitiveString {
        &self.security_token
    }

    fn verify_signature(&self, public_key_bytes: &[u8]) -> Result<(), SealSessionError> {
        let public_key_bytes: [u8; 32] = public_key_bytes.try_into().map_err(|_| {
            SealSessionError::SignatureVerificationFailed(
                "Invalid public key length (must be 32 bytes)".to_string(),
            )
        })?;

        let verifying_key = VerifyingKey::from_bytes(&public_key_bytes).map_err(|e| {
            SealSessionError::SignatureVerificationFailed(format!("Invalid public key: {e}"))
        })?;

        let decoded_sig = STANDARD.decode(&self.signature).map_err(|e| {
            SealSessionError::SignatureVerificationFailed(format!("Invalid base64 signature: {e}"))
        })?;

        let sig_bytes: [u8; 64] = decoded_sig.try_into().map_err(|_| {
            SealSessionError::SignatureVerificationFailed(
                "Invalid signature length (must be 64 bytes)".to_string(),
            )
        })?;

        let signature = Signature::from_bytes(&sig_bytes);
        let signed_message = self.signed_message()?;

        verifying_key
            .verify(&signed_message, &signature)
            .map_err(|e| {
                SealSessionError::SignatureVerificationFailed(format!(
                    "Signature verification failed: {e}"
                ))
            })
    }

    fn extract_tool_name(&self) -> Option<String> {
        // standard MCP tool call is `{ "method": "tools/call", "params": { "name": "..." } }`
        let method = self.payload.get("method")?.as_str()?;
        if method == "tools/call" {
            self.payload
                .get("params")?
                .get("name")?
                .as_str()
                .map(|s| s.to_string())
        } else {
            Some(method.to_string())
        }
    }

    fn extract_arguments(&self) -> Option<Value> {
        let method = self.payload.get("method")?.as_str()?;
        if method == "tools/call" {
            self.payload.get("params")?.get("arguments").cloned()
        } else {
            self.payload.get("params").cloned()
        }
    }

    fn replay_nonce(&self) -> String {
        // Use the base64 Ed25519 signature as the nonce key. The signature
        // is a deterministic function of (security_token, canonical_payload,
        // timestamp) under the agent's private key, so any replay of the
        // same envelope produces the same signature and is detectable.
        self.signature.clone()
    }
}

impl SealEnvelope {
    fn signed_message(&self) -> Result<Vec<u8>, SealSessionError> {
        if self.protocol != "seal/v1" {
            return Err(SealSessionError::MalformedPayload(format!(
                "unsupported SEAL protocol '{}'",
                self.protocol
            )));
        }
        let timestamp = parse_iso8601_timestamp(&self.timestamp)?;
        // To the millisecond: whole seconds admitted an envelope up to
        // 30.999 s off (zaru ITEM-1529).
        let age_ms = (Utc::now() - timestamp).num_milliseconds().unsigned_abs();
        if u128::from(age_ms) > SEAL_FRESHNESS_WINDOW.as_millis() {
            return Err(SealSessionError::ReplayProtectionFailed(format!(
                "envelope timestamp is outside the 30 second freshness window ({age_ms} ms)"
            )));
        }
        // The token is part of the bytes the agent signed; the signature is
        // checked over exactly those bytes.
        canonical_message(self.security_token.expose(), &self.payload, timestamp)
    }
}

/// Normalize an attested Ed25519 public key into the raw 32-byte form stored in SealSession.
///
/// Accepts:
/// - raw 32-byte key material already present as bytes
/// - base64-encoded raw 32-byte key material
/// - PEM/SPKI public keys
/// - base64-encoded Ed25519 SPKI DER public keys
pub fn normalize_public_key_bytes(input: &str) -> Result<Vec<u8>, SealSessionError> {
    const ED25519_SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];

    let trimmed = input.trim();
    let candidate = if trimmed.contains("BEGIN PUBLIC KEY") {
        trimmed
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect::<String>()
    } else {
        trimmed.to_string()
    };

    let decoded = STANDARD
        .decode(&candidate)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&candidate))
        .unwrap_or_else(|_| candidate.as_bytes().to_vec());

    if decoded.len() == 32 {
        return Ok(decoded);
    }

    if decoded.len() == 44 && decoded.starts_with(&ED25519_SPKI_PREFIX) {
        return Ok(decoded[ED25519_SPKI_PREFIX.len()..].to_vec());
    }

    Err(SealSessionError::SignatureVerificationFailed(
        "unsupported Ed25519 public key encoding".to_string(),
    ))
}

fn parse_iso8601_timestamp(input: &str) -> Result<DateTime<Utc>, SealSessionError> {
    DateTime::parse_from_rfc3339(input)
        .map(|ts| ts.with_timezone(&Utc))
        .map_err(|e| {
            SealSessionError::MalformedPayload(format!("invalid SEAL timestamp '{input}': {e}"))
        })
}

/// The largest magnitude an I-JSON number may have (RFC 7493 section 2.2).
const IJSON_LIMIT: u64 = 9_007_199_254_740_991;

/// Refuses a payload outside I-JSON (RFC 7493; SEAL v1 RFC section 7.3): a
/// number that is not finite or whose magnitude exceeds 2^53 - 1, which its
/// signer and its verifier could read as different doubles. It is refused,
/// never rounded.
fn assert_ijson(value: &Value, path: &str) -> Result<(), SealSessionError> {
    match value {
        Value::Number(n) => {
            let within = if let Some(i) = n.as_i64() {
                i.unsigned_abs() <= IJSON_LIMIT
            } else if let Some(u) = n.as_u64() {
                u <= IJSON_LIMIT
            } else {
                n.as_f64()
                    .is_some_and(|f| f.is_finite() && f.abs() <= IJSON_LIMIT as f64)
            };
            if !within {
                return Err(SealSessionError::MalformedPayload(format!(
                    "{path} is outside I-JSON: {n} is not a finite number within +/-(2^53-1)"
                )));
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                assert_ijson(item, &format!("{path}[{i}]"))?;
            }
        }
        Value::Object(members) => {
            for (k, v) in members {
                assert_ijson(v, &format!("{path}.{k}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The JSON Canonicalization Scheme (RFC 8785) serialization of a value:
/// names sorted by UTF-16 code units at every level, ECMAScript number and
/// string serialization, no whitespace.
pub fn canonicalize(value: &Value) -> Result<Vec<u8>, SealSessionError> {
    serde_json_canonicalizer::to_vec(value).map_err(|e| {
        SealSessionError::MalformedPayload(format!("JCS could not serialize the value: {e}"))
    })
}

/// The bytes a SEAL envelope's signature covers (SEAL v1 RFC section 7.3):
/// the JCS serialization of the payload, the token and the timestamp in Unix
/// seconds. A payload outside I-JSON is refused. Signers (the CLI) and the
/// verifier use this one function.
pub fn canonical_message(
    security_token: &str,
    payload: &Value,
    timestamp: DateTime<Utc>,
) -> Result<Vec<u8>, SealSessionError> {
    assert_ijson(payload, "payload")?;
    canonicalize(&serde_json::json!({
        "payload": payload,
        "security_token": security_token,
        "timestamp": timestamp.timestamp(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::SecondsFormat;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    #[test]
    fn test_seal_envelope_verification() {
        // Deterministic test keypair (avoids rand_core version coupling in tests)
        let signing_key = SigningKey::from_bytes(&[1u8; 32]);
        let verifying_key = signing_key.verifying_key();

        let payload_json = json!({
            "method": "tools/call",
            "params": {
                "name": "fs.read",
                "arguments": {
                    "path": "/workspace/demo.txt"
                }
            }
        });

        // Sign the MCP message
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let signature = signing_key.sign(
            &canonical_message(
                "test-jwt.token.here",
                &payload_json,
                parse_iso8601_timestamp(&timestamp).unwrap(),
            )
            .unwrap(),
        );
        let signature_b64 = STANDARD.encode(signature.to_bytes());

        let envelope = SealEnvelope {
            protocol: "seal/v1".to_string(),
            security_token: "test-jwt.token.here".into(),
            signature: signature_b64,
            payload: payload_json.clone(),
            timestamp,
        };

        // Should verify successfully with the public key
        assert!(envelope.verify_signature(verifying_key.as_bytes()).is_ok());

        // Property extraction tests
        assert_eq!(envelope.extract_tool_name(), Some("fs.read".to_string()));
        let args = envelope.extract_arguments().unwrap();
        assert_eq!(
            args.get("path").unwrap().as_str().unwrap(),
            "/workspace/demo.txt"
        );
    }

    #[test]
    fn test_seal_envelope_verification_failure() {
        // Two deterministic but different keypairs
        let signing_key1 = SigningKey::from_bytes(&[2u8; 32]);
        let signing_key2 = SigningKey::from_bytes(&[3u8; 32]);
        let verifying_key2 = signing_key2.verifying_key();

        let payload_json = json!({"method": "something"});

        // Sign with key 1
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let signature = signing_key1.sign(
            &canonical_message(
                "test.jwt",
                &payload_json,
                parse_iso8601_timestamp(&timestamp).unwrap(),
            )
            .unwrap(),
        );
        let signature_b64 = STANDARD.encode(signature.to_bytes());

        let envelope = SealEnvelope {
            protocol: "seal/v1".to_string(),
            security_token: "test.jwt".into(),
            signature: signature_b64,
            payload: payload_json,
            timestamp,
        };

        // Verification with key 2 should fail
        assert!(matches!(
            envelope.verify_signature(verifying_key2.as_bytes()),
            Err(SealSessionError::SignatureVerificationFailed(_))
        ));
    }

    /// An envelope signed over a timestamp `offset_ms` from now.
    fn envelope_at(offset_ms: i64) -> (SealEnvelope, SigningKey) {
        let signing_key = SigningKey::from_bytes(&[4u8; 32]);
        let payload_json = json!({"method": "tools/call", "params": {"name": "fs.read"}});
        let timestamp = (Utc::now() + chrono::Duration::milliseconds(offset_ms))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let signature = signing_key.sign(
            &canonical_message(
                "test.jwt",
                &payload_json,
                parse_iso8601_timestamp(&timestamp).unwrap(),
            )
            .unwrap(),
        );
        let envelope = SealEnvelope {
            protocol: "seal/v1".to_string(),
            security_token: "test.jwt".into(),
            signature: STANDARD.encode(signature.to_bytes()),
            payload: payload_json,
            timestamp,
        };
        (envelope, signing_key)
    }

    /// zaru ITEM-1529: the freshness window is 30 s to the millisecond. A
    /// correctly signed envelope 30.5 s from now, either side, is refused
    /// for its age; whole seconds admitted one up to 30.999 s off. One 29.5 s
    /// off is still admitted.
    #[test]
    fn an_envelope_just_past_30_seconds_is_refused_for_its_age() {
        for offset_ms in [-30_500, 30_500] {
            let (envelope, key) = envelope_at(offset_ms);
            assert!(
                matches!(
                    envelope.verify_signature(key.verifying_key().as_bytes()),
                    Err(SealSessionError::ReplayProtectionFailed(_))
                ),
                "{offset_ms} ms was admitted"
            );
        }
        for offset_ms in [-29_500, 29_500] {
            let (envelope, key) = envelope_at(offset_ms);
            assert!(
                envelope
                    .verify_signature(key.verifying_key().as_bytes())
                    .is_ok(),
                "{offset_ms} ms was refused"
            );
        }
    }

    /// The nonce is the signature as it is written, so one signature has one
    /// spelling: a copy that names another part of the signed second carries
    /// the same nonce, and one that spells the signature another way (other
    /// spare bits in its last character, no padding) is refused.
    #[test]
    fn a_copy_of_an_envelope_has_no_other_nonce() {
        let (envelope, key) = envelope_at(0);
        let public_key = key.verifying_key();
        let copy_with = |signature: String, timestamp: String| SealEnvelope {
            protocol: envelope.protocol.clone(),
            security_token: "test.jwt".into(),
            signature,
            payload: envelope.payload.clone(),
            timestamp,
        };

        let second = parse_iso8601_timestamp(&envelope.timestamp)
            .unwrap()
            .timestamp();
        let copy = copy_with(
            envelope.signature.clone(),
            DateTime::from_timestamp(second, 999_000_000)
                .unwrap()
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        );
        assert!(copy.verify_signature(public_key.as_bytes()).is_ok());
        assert_eq!(copy.replay_nonce(), envelope.replay_nonce());

        // 64 bytes: the last of 86 characters carries two bits of them and
        // four spare ones, which the canonical spelling leaves zero.
        let (body, last) = envelope.signature.trim_end_matches('=').split_at(85);
        let spare_bits_set = match last {
            "A" => "B",
            "Q" => "R",
            "g" => "h",
            "w" => "x",
            other => panic!("not a canonical last character: {other}"),
        };
        for respelled in [format!("{body}{spare_bits_set}=="), format!("{body}{last}")] {
            let copy = copy_with(respelled.clone(), envelope.timestamp.clone());
            assert!(
                copy.verify_signature(public_key.as_bytes()).is_err(),
                "{respelled} was admitted"
            );
        }
    }

    /// The SEAL v1 vectors every implementation is tested against
    /// (seal-protocol `test-vectors/canonical-json.json`, RFC section 7.3).
    const VECTORS: &str = include_str!("canonical-json.json");

    fn vectors() -> Value {
        serde_json::from_str(VECTORS).unwrap()
    }

    #[test]
    fn a_value_is_serialized_as_jcs_for_every_shared_vector() {
        for v in vectors()["canonicalize"].as_array().unwrap() {
            let value: Value = serde_json::from_str(v["input"].as_str().unwrap()).unwrap();
            let bytes = canonicalize(&value).unwrap();
            assert_eq!(
                std::str::from_utf8(&bytes).unwrap(),
                v["expected"].as_str().unwrap(),
                "{}",
                v["name"]
            );
        }
    }

    /// Each shared envelope's canonical message is the vector's, and the
    /// vector's signature verifies over it.
    #[test]
    fn each_shared_envelope_is_verified_over_its_vectors_bytes() {
        let envelopes = &vectors()["envelopes"];
        let key = STANDARD
            .decode(envelopes["public_key_base64"].as_str().unwrap())
            .unwrap();
        let key = VerifyingKey::from_bytes(&key.try_into().unwrap()).unwrap();
        for c in envelopes["cases"].as_array().unwrap() {
            let payload: Value = serde_json::from_str(c["payload"].as_str().unwrap()).unwrap();
            let at = parse_iso8601_timestamp(c["timestamp"].as_str().unwrap()).unwrap();
            let message =
                canonical_message(c["security_token"].as_str().unwrap(), &payload, at).unwrap();
            assert_eq!(
                std::str::from_utf8(&message).unwrap(),
                c["canonical"].as_str().unwrap(),
                "{}",
                c["name"]
            );
            let signature = STANDARD.decode(c["signature"].as_str().unwrap()).unwrap();
            let signature = Signature::from_slice(&signature).unwrap();
            key.verify(&message, &signature)
                .unwrap_or_else(|e| panic!("{}: {e}", c["name"]));
        }
    }

    /// A payload outside I-JSON is refused as malformed before its
    /// signature is checked, never rounded.
    #[test]
    fn a_payload_outside_ijson_is_refused_before_its_signature_is_checked() {
        let key = SigningKey::from_bytes(&[4u8; 32]).verifying_key();
        for r in vectors()["refuse_at_signing_and_verification"]
            .as_array()
            .unwrap()
        {
            let envelope = SealEnvelope {
                protocol: "seal/v1".to_string(),
                security_token: "t".into(),
                signature: STANDARD.encode([0u8; 64]),
                payload: serde_json::from_str(r["payload"].as_str().unwrap()).unwrap(),
                timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            };
            match envelope.verify_signature(key.as_bytes()) {
                Err(SealSessionError::MalformedPayload(m)) => {
                    assert!(m.contains("I-JSON"), "{}: {m}", r["name"])
                }
                other => panic!("{}: {other:?}", r["name"]),
            }
        }
    }

    #[test]
    fn normalize_public_key_accepts_spki_der_base64() {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let mut spki = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        spki.extend_from_slice(verifying_key.as_bytes());
        let encoded = STANDARD.encode(spki);

        let normalized = normalize_public_key_bytes(&encoded).unwrap();
        assert_eq!(normalized, verifying_key.as_bytes());
    }

    /// The envelope as an agent sends it. Captured from the derived serde
    /// form while `security_token` was a `String`.
    const ENVELOPE_FIXTURE: &str = r#"{"protocol":"seal/v1","security_token":"Mk7-seal-envelope-token-marker","signature":"c2lnbmF0dXJl","payload":{"method":"tools/call","params":{"name":"fs.read"}},"timestamp":"2026-09-28T00:00:00.000Z"}"#;

    #[test]
    fn seal_envelope_debug_does_not_print_the_security_token() {
        let envelope: SealEnvelope = serde_json::from_str(ENVELOPE_FIXTURE).unwrap();
        let printed = format!("{envelope:?}");
        assert!(
            !printed.contains("Mk7-seal-envelope-token-marker"),
            "SealEnvelope's Debug printed its security token: {printed}"
        );
        assert!(
            printed.contains("seal/v1"),
            "Debug lost the protocol: {printed}"
        );
    }

    #[test]
    fn seal_envelope_wire_form_is_unchanged() {
        let envelope: SealEnvelope = serde_json::from_str(ENVELOPE_FIXTURE).unwrap();
        assert_eq!(serde_json::to_string(&envelope).unwrap(), ENVELOPE_FIXTURE);
    }
}
