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
use aegis_orchestrator_core::infrastructure::seal::envelope;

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

/// The security context a session presenting `key` is attested in: for an
/// `aegis_*` API key, which carries no claims, its person's tier as the
/// orchestrator reports it for the key; else the access token's
/// ([`security_context_of`]).
pub async fn security_context_for(client: &DaemonClient, key: &str) -> Result<String> {
    if !key.starts_with("aegis_") {
        return security_context_of(key);
    }
    match validate_api_key(client).await?.zaru_tier {
        Some(tier) if !tier.is_empty() => Ok(format!("zaru-{tier}")),
        _ => anyhow::bail!(
            "This command acts for a person in their own or a team's workspace; the API key is not a person's. Use a key made in Zaru, under Settings, API keys."
        ),
    }
}

/// What the orchestrator reports for the API key a client presents
/// (`POST /v1/api-keys/validate`).
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct KeyFacts {
    /// The key's person's tier; none for an operator's key.
    #[serde(default)]
    pub zaru_tier: Option<String>,
    /// The profile stored for the key, which governs every call it makes.
    #[serde(default)]
    pub profile: Option<uuid::Uuid>,
}

/// Ask the orchestrator what the API key `client` presents is. The key is
/// sent only as the client's bearer, never shown.
pub async fn validate_api_key(client: &DaemonClient) -> Result<KeyFacts> {
    let response = client
        .request(
            reqwest::Method::POST,
            format!("{}/v1/api-keys/validate", client.base_url()),
        )
        .send()
        .await
        .context("Failed to reach the orchestrator to check the API key")?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        anyhow::bail!(
            "The API key was refused ({status}): {}",
            refusal_sentence(&body)
        );
    }
    serde_json::from_value(body).context("The orchestrator's answer for the API key was not read")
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

/// The bytes a SEAL envelope's signature covers: the orchestrator's own
/// canonical form (JCS, RFC 8785; SEAL v1 RFC section 7.3), which refuses a
/// payload outside I-JSON.
pub(crate) fn canonical_message(
    security_token: &str,
    payload: &Value,
    timestamp: DateTime<Utc>,
) -> Result<Vec<u8>> {
    envelope::canonical_message(security_token, payload, timestamp)
        .map_err(|e| anyhow::anyhow!("The call could not be signed: {e}"))
}

/// An attested SEAL session.
pub struct SealSession {
    client: DaemonClient,
    signing_key: SigningKey,
    security_token: SensitiveString,
    /// The profile each call names in `_meta.profile` (`aegis profile use`).
    profile: Option<uuid::Uuid>,
    /// The Zaru web origin a refusal's page is shown under.
    web_origin: Option<String>,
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
            profile: None,
            web_origin: None,
        })
    }

    /// Name `profile` in every call's `_meta.profile`; `None` names none.
    pub fn with_profile(mut self, profile: Option<uuid::Uuid>) -> Self {
        self.profile = profile;
        self
    }

    /// Show a refusal's page under the Zaru web origin `origin`.
    pub fn with_web_origin(mut self, origin: Option<String>) -> Self {
        self.web_origin = origin;
        self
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

    /// The signed envelope of a call of the tool `name` with `arguments`, at
    /// `now`, naming the session's profile.
    pub(crate) fn tool_envelope(
        &self,
        name: &str,
        arguments: Value,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let mut params = json!({ "name": name, "arguments": arguments });
        if let Some(profile) = self.profile {
            params["_meta"] = json!({ "profile": profile.to_string() });
        }
        self.envelope(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": params,
            }),
            now,
        )
    }

    /// Call the tool `name` with `arguments`; its answer, or the refusal's
    /// sentence as the error.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let envelope = self.tool_envelope(name, arguments, Utc::now())?;
        let (status, body) = post_envelope(&self.client, None, &envelope)
            .await
            .with_context(|| format!("Failed to call {name}"))?;
        if !status.is_success() {
            anyhow::bail!(
                "{name} was refused ({status}): {}",
                refusal_text(&body, self.web_origin.as_deref())
            );
        }
        Ok(body)
    }

    /// The client the session was attested over.
    pub fn client(&self) -> &DaemonClient {
        &self.client
    }
}

/// Send `envelope`, as given, to a SEAL invoke route: the orchestrator's,
/// over `client` with its bearer and workspace, or, when `url` is the base
/// URL of another SEAL endpoint (a SEAL gateway), that endpoint's, which is
/// sent the envelope and nothing else. The status and body it answered.
pub(crate) async fn post_envelope(
    client: &DaemonClient,
    url: Option<&str>,
    envelope: &Value,
) -> Result<(reqwest::StatusCode, Value)> {
    let request = match url {
        Some(base) => {
            reqwest::Client::new().post(format!("{}/v1/seal/invoke", base.trim_end_matches('/')))
        }
        None => client.request(
            reqwest::Method::POST,
            format!("{}/v1/seal/invoke", client.base_url()),
        ),
    };
    let response = request
        .json(envelope)
        .send()
        .await
        .context("Failed to reach the SEAL endpoint")?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    Ok((status, body))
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

/// A refusal as the CLI tells it: its sentence and, where it names the page
/// that grants what it needs (`error.needs.page`, a `TOOL_NOT_IN_PROFILE`
/// refusal's profile page), that page under the Zaru web origin `origin`.
pub(crate) fn refusal_text(body: &Value, origin: Option<&str>) -> String {
    let sentence = refusal_sentence(body);
    let needs = body.pointer("/error/needs");
    let page = needs.and_then(|n| n.get("page")).and_then(Value::as_str);
    let family = needs.and_then(|n| n.get("family")).and_then(Value::as_str);
    let origin = origin.unwrap_or_default();
    match (page, family) {
        (Some(page), Some("profile")) => format!(
            "{sentence}\nGrant it at {origin}{page}, or choose another profile with `aegis profile use`."
        ),
        (Some(page), _) => format!("{sentence}\nSee {origin}{page}"),
        (None, _) => sentence,
    }
}

/// A SEAL session for the person the active session signs in as, in
/// `workspace`, at `host`:`port`: attested in the person's tier, every call
/// naming the profile chosen with `aegis profile use`.
pub async fn person_session(
    host: &str,
    port: u16,
    workspace: Option<String>,
) -> Result<SealSession> {
    let key = crate::auth::require_key().await?;
    let client = DaemonClient::new(host, port)?.with_auth(key.clone());
    let context = security_context_for(&client, &key).await?;
    // The profile chosen in this workspace, and no other's.
    let profile = crate::auth::profile_for(workspace.as_deref())?.map(|p| p.id);
    SealSession::attest(client.with_tenant(workspace), &context)
        .await
        .map(|session| {
            session
                .with_profile(profile)
                .with_web_origin(crate::auth::web_origin())
        })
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
            profile: None,
            web_origin: None,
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

    /// A fake orchestrator: attest, invoke (recording each envelope's
    /// payload and answering `answer`), and the key validation route
    /// answering `validated`.
    async fn fake(
        answer: (u16, Value),
        validated: Value,
    ) -> (std::sync::Arc<std::sync::Mutex<Vec<Value>>>, DaemonClient) {
        use axum::extract::State;
        use axum::routing::post;
        type Seen = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
        let seen: Seen = Default::default();
        let app = axum::Router::new()
            .route(
                "/v1/seal/attest",
                post(|| async { axum::Json(json!({"status": "ok", "security_token": "t"})) }),
            )
            .route(
                "/v1/seal/invoke",
                post(
                    move |State(seen): State<Seen>, axum::Json(e): axum::Json<Value>| async move {
                        seen.lock().unwrap().push(e["payload"].clone());
                        (
                            axum::http::StatusCode::from_u16(answer.0).unwrap(),
                            axum::Json(answer.1.clone()),
                        )
                    },
                ),
            )
            .route(
                "/v1/api-keys/validate",
                post(move || async move { axum::Json(validated.clone()) }),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = DaemonClient::new("127.0.0.1", port)
            .unwrap()
            .with_auth("person-access-token".to_string());
        (seen, client)
    }

    const PROFILE: &str = "5b0c1d2e-3f40-4152-8364-758697a8b9ca";

    /// `aegis profile use`: every tool call names the chosen profile in its
    /// signed payload's `params._meta.profile`, which core reads.
    #[tokio::test]
    async fn a_call_on_a_chosen_profile_names_it_in_meta() {
        let (seen, client) = fake((200, json!({"ok": true})), Value::Null).await;
        let session = SealSession::attest(client, "zaru-pro")
            .await
            .unwrap()
            .with_profile(Some(uuid::Uuid::parse_str(PROFILE).unwrap()));
        session
            .call_tool("aegis.secret.list", json!({}))
            .await
            .unwrap();
        let payloads = seen.lock().unwrap().clone();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["params"]["_meta"], json!({"profile": PROFILE}));
        assert_eq!(payloads[0]["params"]["name"], "aegis.secret.list");
    }

    /// With no profile chosen, a call carries no `_meta` at all.
    #[tokio::test]
    async fn a_call_with_no_profile_chosen_carries_no_meta() {
        let (seen, client) = fake((200, json!({"ok": true})), Value::Null).await;
        let session = SealSession::attest(client, "zaru-pro")
            .await
            .unwrap()
            .with_profile(None);
        session
            .call_tool("aegis.secret.list", json!({}))
            .await
            .unwrap();
        let payloads = seen.lock().unwrap().clone();
        assert!(payloads[0]["params"].get("_meta").is_none(), "{payloads:?}");
    }

    fn not_in_profile() -> Value {
        json!({
            "status": "policy_violation",
            "error": {
                "code": "TOOL_NOT_IN_PROFILE",
                "message": "This tool is not in the profile chosen for this conversation.",
                "context": null,
                "tool": "aegis.secret.write",
                "needs": {"family": "profile", "page": format!("/vault/profiles/{PROFILE}")},
            }
        })
    }

    /// A refusal is told with core's sentence and, where it names the page
    /// that grants the tool, that page in Zaru.
    #[test]
    fn a_tool_not_in_the_profile_is_told_with_its_sentence_and_page() {
        let told = refusal_text(&not_in_profile(), Some("https://ask.myzaru.com"));
        assert!(
            told.contains("This tool is not in the profile chosen for this conversation."),
            "{told}"
        );
        assert!(
            told.contains(&format!("https://ask.myzaru.com/vault/profiles/{PROFILE}")),
            "{told}"
        );
        let bare = refusal_text(&not_in_profile(), None);
        assert!(
            bare.contains(&format!("/vault/profiles/{PROFILE}")),
            "{bare}"
        );
        let plain = refusal_text(&json!({"error": {"message": "No."}}), Some("https://ask.x"));
        assert_eq!(plain, "No.");
    }

    /// A stored profile core no longer finds in the workspace is refused
    /// with core's sentence and how to choose another; the CLI never falls
    /// back to no profile.
    #[test]
    fn a_gone_profile_is_told_with_cores_sentence_and_how_to_choose() {
        let gone = json!({
            "status": "invalid_arguments",
            "error": {
                "code": "INVALID_ARGUMENTS",
                "message": "The profile chosen for this run no longer exists.",
                "context": null,
                "tool": "aegis.secret.list",
                "needs": {"family": "profile", "page": "/vault/profiles"},
            }
        });
        let told = refusal_text(&gone, Some("https://ask.myzaru.com"));
        assert!(
            told.starts_with("The profile chosen for this run no longer exists."),
            "{told}"
        );
        assert!(
            told.contains("https://ask.myzaru.com/vault/profiles"),
            "{told}"
        );
        assert!(told.contains("aegis profile use"), "{told}");
    }

    /// The call's error carries the same text.
    #[tokio::test]
    async fn a_refused_call_errs_with_the_sentence_and_page() {
        let (_, client) = fake((403, not_in_profile()), Value::Null).await;
        let session = SealSession::attest(client, "zaru-pro")
            .await
            .unwrap()
            .with_web_origin(Some("https://ask.myzaru.com".to_string()));
        let err = session
            .call_tool("aegis.secret.write", json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not in the profile"), "{err}");
        assert!(
            err.contains(&format!("https://ask.myzaru.com/vault/profiles/{PROFILE}")),
            "{err}"
        );
    }

    /// An `aegis_*` key carries no claims: its session is attested in its
    /// person's tier as the orchestrator reports it for the key.
    #[tokio::test]
    async fn an_api_key_session_is_attested_in_its_persons_tier() {
        let (_, client) = fake(
            (200, Value::Null),
            json!({"zaru_tier": "pro", "profile": PROFILE, "workspace": "u-1"}),
        )
        .await;
        assert_eq!(
            security_context_for(&client, "aegis_Mk7-key-marker")
                .await
                .unwrap(),
            "zaru-pro"
        );
        let facts = validate_api_key(&client).await.unwrap();
        assert_eq!(facts.profile, Some(uuid::Uuid::parse_str(PROFILE).unwrap()));
        assert_eq!(facts.zaru_tier.as_deref(), Some("pro"));
    }

    /// A key with no person's tier (an operator's) is refused the person's
    /// tools with a sentence that never shows the key.
    #[tokio::test]
    async fn a_key_with_no_tier_is_refused_without_showing_it() {
        let (_, client) = fake(
            (200, Value::Null),
            json!({"zaru_tier": null, "profile": null}),
        )
        .await;
        let err = security_context_for(&client, "aegis_Mk7-key-marker")
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("Mk7-key-marker"), "{err}");
        assert!(err.contains("person"), "{err}");
    }
}
