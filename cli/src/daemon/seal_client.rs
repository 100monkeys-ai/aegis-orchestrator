// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A SEAL session for the CLI: the tools a person calls through the
//! orchestrator's `/v1/seal/attest` and `/v1/seal/invoke`, as the Zaru MCP
//! server calls them, so the same gates apply (the approval gate among them).
//!
//! The session's Ed25519 key is made for the session and never stored; the
//! orchestrator binds it to the person's verified identity and, in a team
//! workspace, to the team's tenant (`X-Tenant-Id`, membership checked).

use anyhow::{Context, Result};
use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::secrets::SensitiveString;

use super::DaemonClient;

/// The security context a person's session is attested in: `zaru-<tier>`,
/// from the access token's `zaru_tier` claim. An operator's token carries
/// no tier; the person's tools are refused for it with a sentence.
pub fn security_context_of(access_token: &str) -> Result<String> {
    let claims = token_claims(access_token)
        .context("The session's access token could not be read. Run 'aegis auth login' again.")?;
    match claims.get("zaru_tier").and_then(Value::as_str) {
        Some(tier) if !tier.is_empty() => Ok(format!("zaru-{tier}")),
        _ => anyhow::bail!(
            "This command acts for a person in their own or a team's workspace; the session is not a person's. Run 'aegis auth login' (without --operator)."
        ),
    }
}

/// An access token's claims, read without verification: the orchestrator
/// verifies the token; the CLI reads only what it shows or sends back.
fn token_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The largest magnitude an I-JSON number may have (RFC 7493 section 2.2).
const IJSON_LIMIT: f64 = 9_007_199_254_740_991.0;

/// Refuses a payload outside I-JSON (RFC 7493): a number that is not finite
/// or whose magnitude exceeds 2^53 - 1 is never signed, since its signer
/// and its verifier could read it as different doubles (SEAL v1 RFC
/// section 7.3).
fn assert_ijson(value: &Value, path: &str) -> Result<()> {
    match value {
        Value::Number(n) => {
            let within = match (n.as_i64(), n.as_u64(), n.as_f64()) {
                (Some(i), _, _) => i.unsigned_abs() <= IJSON_LIMIT as u64,
                (_, Some(u), _) => u <= IJSON_LIMIT as u64,
                (_, _, Some(f)) => f.is_finite() && f.abs() <= IJSON_LIMIT,
                _ => false,
            };
            anyhow::ensure!(
                within,
                "{path} is outside I-JSON: {n} is not a finite number within +/-(2^53-1)"
            );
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

/// The JCS serialization (RFC 8785) of a value.
fn jcs(value: &Value) -> Result<Vec<u8>> {
    serde_json_canonicalizer::to_vec(value).context("JCS could not serialize the value")
}

/// The bytes a SEAL envelope's signature covers (SEAL v1 RFC section 7.3):
/// the JCS serialization of the payload, the token and the timestamp in
/// seconds. A payload outside I-JSON is refused.
pub(crate) fn canonical_message(
    security_token: &str,
    payload: &Value,
    timestamp: DateTime<Utc>,
) -> Result<Vec<u8>> {
    assert_ijson(payload, "payload")?;
    jcs(&json!({
        "payload": payload,
        "security_token": security_token,
        "timestamp": timestamp.timestamp(),
    }))
}

/// An attested SEAL session.
pub struct SealSession {
    client: DaemonClient,
    signing_key: SigningKey,
    security_token: SensitiveString,
}

impl SealSession {
    /// A session key made now, never stored.
    fn new_key() -> SigningKey {
        use rand::Rng;
        let mut seed = [0u8; 32];
        rand::rng().fill(&mut seed);
        SigningKey::from_bytes(&seed)
    }

    /// Attest a new session over `client` (its bearer and workspace) in
    /// `security_context`.
    pub async fn attest(client: DaemonClient, security_context: &str) -> Result<Self> {
        Self::attest_with_key(client, security_context, Self::new_key()).await
    }

    pub(crate) async fn attest_with_key(
        client: DaemonClient,
        security_context: &str,
        signing_key: SigningKey,
    ) -> Result<Self> {
        let public_key = base64::engine::general_purpose::STANDARD
            .encode(signing_key.verifying_key().as_bytes());
        let response = client
            .request(
                reqwest::Method::POST,
                format!("{}/v1/seal/attest", client.base_url()),
            )
            .json(&json!({
                "public_key": public_key,
                "security_context": security_context,
            }))
            .send()
            .await
            .context("Failed to reach the orchestrator to start a session")?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!(
                "The session was refused ({status}): {}",
                refusal_sentence(&body)
            );
        }
        let token = body
            .get("security_token")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("The orchestrator answered no session token."))?;
        Ok(Self {
            client,
            signing_key,
            security_token: token.to_string().into(),
        })
    }

    /// The envelope of `payload`, signed at `now`; a payload outside I-JSON
    /// is refused.
    pub(crate) fn envelope(&self, payload: Value, now: DateTime<Utc>) -> Result<Value> {
        let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        let signature = self.signing_key.sign(&canonical_message(
            self.security_token.expose(),
            &payload,
            now,
        )?);
        Ok(json!({
            "protocol": "seal/v1",
            // Read to send as the session's bearer, inside the envelope.
            "security_token": self.security_token.expose(),
            "signature": base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()),
            "payload": payload,
            "timestamp": timestamp,
        }))
    }

    /// Call the tool `name` with `arguments`; its answer, or the refusal's
    /// sentence as the error.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let response = self
            .client
            .request(
                reqwest::Method::POST,
                format!("{}/v1/seal/invoke", self.client.base_url()),
            )
            .json(&self.envelope(payload, Utc::now())?)
            .send()
            .await
            .with_context(|| format!("Failed to reach the orchestrator to call {name}"))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!("{name} was refused ({status}): {}", refusal_sentence(&body));
        }
        Ok(body)
    }

    /// The client the session was attested over.
    pub fn client(&self) -> &DaemonClient {
        &self.client
    }
}

/// The sentence a refusal is told with: its `error.message`, its `error`,
/// or the body as sent.
pub(crate) fn refusal_sentence(body: &Value) -> String {
    body.pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| body.get("error").and_then(Value::as_str))
        .or_else(|| body.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::seal_session::EnvelopeVerifier;
    use aegis_orchestrator_core::infrastructure::seal::envelope::SealEnvelope;

    fn token_with(claims: Value) -> String {
        let b64 = |v: &Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
        };
        format!("{}.{}.sig", b64(&json!({"alg": "RS256"})), b64(&claims))
    }

    #[test]
    fn a_persons_session_is_attested_in_their_tiers_context() {
        let token = token_with(json!({"sub": "kc-1", "zaru_tier": "pro"}));
        assert_eq!(security_context_of(&token).unwrap(), "zaru-pro");
    }

    #[test]
    fn an_operators_session_is_refused_the_persons_tools_with_a_sentence() {
        let token = token_with(json!({"sub": "op-1", "aegis_role": "aegis:operator"}));
        let refused = security_context_of(&token).unwrap_err().to_string();
        assert!(refused.contains("--operator"), "{refused}");
    }

    /// The SEAL v1 vectors every implementation is tested against
    /// (seal-protocol `test-vectors/canonical-json.json`, RFC section 7.3).
    const VECTORS: &str =
        include_str!("../../../orchestrator/core/src/infrastructure/seal/canonical-json.json");

    fn vectors() -> Value {
        serde_json::from_str(VECTORS).unwrap()
    }

    #[test]
    fn a_value_is_serialized_as_jcs_for_every_shared_vector() {
        for v in vectors()["canonicalize"].as_array().unwrap() {
            let value: Value = serde_json::from_str(v["input"].as_str().unwrap()).unwrap();
            let bytes = jcs(&value).unwrap();
            assert_eq!(
                std::str::from_utf8(&bytes).unwrap(),
                v["expected"].as_str().unwrap(),
                "{}",
                v["name"]
            );
        }
    }

    /// The CLI signs each vector's canonical message, and its signature is
    /// the vector's under the same test key.
    #[test]
    fn each_shared_envelope_is_signed_as_its_vector() {
        let envelopes = &vectors()["envelopes"];
        let seed: [u8; 32] = (0u8..32).collect::<Vec<_>>().try_into().unwrap();
        assert_eq!(
            hex_of(&seed),
            envelopes["private_key_seed_hex"].as_str().unwrap()
        );
        let key = SigningKey::from_bytes(&seed);
        for c in envelopes["cases"].as_array().unwrap() {
            let payload: Value = serde_json::from_str(c["payload"].as_str().unwrap()).unwrap();
            let at = DateTime::parse_from_rfc3339(c["timestamp"].as_str().unwrap())
                .unwrap()
                .with_timezone(&Utc);
            let message =
                canonical_message(c["security_token"].as_str().unwrap(), &payload, at).unwrap();
            assert_eq!(
                std::str::from_utf8(&message).unwrap(),
                c["canonical"].as_str().unwrap(),
                "{}",
                c["name"]
            );
            let signature =
                base64::engine::general_purpose::STANDARD.encode(key.sign(&message).to_bytes());
            assert_eq!(signature, c["signature"].as_str().unwrap(), "{}", c["name"]);
        }
    }

    /// A payload outside I-JSON is refused before it is signed, never
    /// rounded.
    #[test]
    fn a_payload_outside_ijson_is_refused_before_signing() {
        for r in vectors()["refuse_at_signing_and_verification"]
            .as_array()
            .unwrap()
        {
            let payload: Value = serde_json::from_str(r["payload"].as_str().unwrap()).unwrap();
            let refused = canonical_message("t", &payload, Utc::now()).unwrap_err();
            assert!(
                refused.to_string().contains("I-JSON"),
                "{}: {refused}",
                r["name"]
            );
        }
    }

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The envelope the CLI signs is one the orchestrator's own verifier
    /// accepts.
    #[test]
    fn the_envelope_verifies_under_the_orchestrators_verifier() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let session = SealSession {
            client: DaemonClient::new("127.0.0.1", 8088).unwrap(),
            signing_key: key.clone(),
            security_token: "Mk7-seal-session-token".to_string().into(),
        };
        let envelope = session.envelope(
            json!({"method": "tools/call", "params": {"name": "aegis.secret.list", "arguments": {}}}),
            Utc::now(),
        )
        .unwrap();
        let parsed = SealEnvelope {
            protocol: envelope["protocol"].as_str().unwrap().to_string(),
            security_token: envelope["security_token"]
                .as_str()
                .unwrap()
                .to_string()
                .into(),
            signature: envelope["signature"].as_str().unwrap().to_string(),
            payload: envelope["payload"].clone(),
            timestamp: envelope["timestamp"].as_str().unwrap().to_string(),
        };
        parsed
            .verify_signature(key.verifying_key().as_bytes())
            .expect("the orchestrator's verifier accepts the CLI's envelope");
    }
}
