// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An edge host is added by a person, on Zaru's page for it: the page's call
//! comes to the action's own route on the person's own sign-in. Any other call
//! of `aegis.edge.enrollment.issue` has no token made, and its answer says
//! where a person adds a host. Driven through the real
//! `ToolInvocationService`, by both routes a signed call can take.

use super::approval_gate_tests::{harness, harness_gating, security_context, Harness, USER};
use super::*;
use crate::api::rest::sealed::route_action;
use crate::application::edge::issue_enrollment_token::{
    EnrollmentCaller, EnrollmentTokenIssuer, IssuedEnrollmentToken,
};
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::AttestingCredential;
use crate::domain::secrets::SensitiveString;
use crate::domain::tool_approval::ApprovalContract;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use async_trait::async_trait;
use serde_json::json;

const ISSUE: &str = "aegis.edge.enrollment.issue";
const TOKEN: &str = "Mk7-enrollment-token-marker";

/// Issues a marked token, and keeps who asked for each and by which door.
#[derive(Default)]
struct Issuer(parking_lot::Mutex<Vec<(String, String)>>);

impl Issuer {
    fn asked(&self) -> Vec<(String, String)> {
        self.0.lock().clone()
    }
}

#[async_trait]
impl EnrollmentTokenIssuer for Issuer {
    async fn issue(
        &self,
        _: &TenantId,
        _: &str,
        caller: EnrollmentCaller<'_>,
    ) -> anyhow::Result<IssuedEnrollmentToken> {
        let EnrollmentCaller::Attested(call) = caller else {
            anyhow::bail!("the call is not attested");
        };
        let asked = (call.principal.clone(), call.via.clone());
        self.0.lock().push(asked);
        Ok(IssuedEnrollmentToken {
            token: SensitiveString::new(TOKEN.to_string()),
            expires_at: chrono::Utc::now(),
            controller_endpoint: "controller:50051".into(),
            qr_payload: SensitiveString::new(TOKEN.to_string()),
            command_hint: SensitiveString::new(TOKEN.to_string()),
        })
    }
}

fn issuing(mut h: Harness) -> (Harness, Arc<Issuer>) {
    let issuer = Arc::new(Issuer::default());
    h.service = h.service.with_enrollment_token_issuer(issuer.clone());
    (h, issuer)
}

/// [`at_the_route_from`] Zaru's own client.
async fn at_the_route(
    h: &Harness,
    execution: ExecutionId,
    credential: AttestingCredential,
) -> Value {
    at_the_route_from(h, execution, credential, Some("zaru-client")).await
}

/// A signed call at `POST /v1/edge/enrollment-tokens`, on a session of
/// `USER`'s for `execution` that `credential` attested, signed in with
/// `client`; its answer's body.
async fn at_the_route_from(
    h: &Harness,
    execution: ExecutionId,
    credential: AttestingCredential,
    client: Option<&str>,
) -> Value {
    let arguments = json!({ "issued_to": "laptop" });
    sent_to_the_route(h, execution, credential, client, ISSUE, &[], arguments)
        .await
        .1
}

/// A signed call of `tool` with `arguments` at its own route, whose path
/// fixes `bound`, on a session as [`at_the_route_from`]'s; its answer's
/// status and body.
pub(super) async fn sent_to_the_route(
    h: &Harness,
    execution: ExecutionId,
    credential: AttestingCredential,
    client: Option<&str>,
    tool: &str,
    bound: &[(&str, &str)],
    arguments: Value,
) -> (axum::http::StatusCode, Value) {
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};
    let key = SigningKey::from_bytes(&[9u8; 32]);
    let public = key.verifying_key().as_bytes().to_vec();
    let token = h
        .session_attested(execution, public, security_context("aegis.*"), credential)
        .await;
    let session = h
        .sessions
        .find_active_by_security_token(&SensitiveString::new(token.clone()))
        .await
        .unwrap()
        .expect("the session is saved");
    let session = session.with_sign_in_client(client.map(str::to_string));
    h.sessions.save(session).await.unwrap();
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let signed_at = chrono::DateTime::parse_from_rfc3339(&timestamp)
        .unwrap()
        .with_timezone(&chrono::Utc);
    let message =
        crate::infrastructure::seal::envelope::canonical_message(&token, &payload, signed_at)
            .unwrap();
    let signature = key.sign(&message).to_bytes();
    let body = json!({
        "protocol": "seal/v1",
        "security_token": token,
        "signature": base64::engine::general_purpose::STANDARD.encode(signature),
        "payload": payload,
        "timestamp": timestamp,
    });
    let body = body.to_string();
    let answer = route_action(Some(&h.service), tool, bound, body.as_bytes()).await;
    let status = answer.status();
    let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// The answer says where a person adds a host, and holds no token: in the
/// tool's own `error`, or in the `message` of the route's refusal.
fn assert_names_the_page(answer: &Value) {
    let sentence = answer["message"].as_str().or(answer["error"].as_str());
    let sentence = sentence.unwrap_or_default();
    assert!(sentence.contains("Enroll host"), "{answer}");
    assert!(sentence.contains("/vault/edge-hosts"), "{answer}");
    assert!(!answer.to_string().contains(TOKEN), "{answer}");
}

#[tokio::test]
async fn a_person_adds_a_host_on_the_page_without_a_card() {
    let (h, issuer) = issuing(harness().await);
    let answer = at_the_route(&h, ExecutionId::new(), AttestingCredential::Interactive).await;
    assert_eq!(answer["token"], TOKEN, "{answer}");
    let asked = vec![(USER.to_string(), "own_sign_in".to_string())];
    assert_eq!(issuer.asked(), asked);
    assert!(h.rows().await.is_empty());
}

/// A chat's call is made on the person's own sign-in too, by the other route.
/// Nothing the call says of itself makes it the page's.
#[tokio::test]
async fn a_chats_call_has_no_token_made() {
    let (h, issuer) = issuing(harness().await);
    let token = h
        .session_by(ExecutionId::new(), AttestingCredential::Interactive)
        .await;
    let args = json!({ "issued_to": "laptop", "own_sign_in_at_route": true });
    for meta in [None, Some(json!({ "own_sign_in_at_route": true }))] {
        let answer = h.route_tool(&token, ISSUE, args.clone(), meta).await;
        assert_names_the_page(&answer.unwrap());
    }
    assert!(issuer.asked().is_empty());
}

#[tokio::test]
async fn a_call_on_an_api_key_has_no_token_made_by_either_route() {
    let (h, issuer) = issuing(harness().await);
    let key = AttestingCredential::ApiKey { profile: None };
    assert_names_the_page(&at_the_route(&h, ExecutionId::new(), key).await);
    let token = h.session_by(ExecutionId::new(), key).await;
    let args = json!({ "issued_to": "laptop" });
    let answer = h.route_tool(&token, ISSUE, args, None).await;
    assert_names_the_page(&answer.unwrap());
    assert!(issuer.asked().is_empty());
}

/// A sign-in is Zaru's only when its session names Zaru's own client. One
/// with another client is not, whether it is ours or unknown, and one that
/// names no client is not known to be.
#[tokio::test]
async fn only_a_sign_in_to_zaru_has_a_token_made() {
    let (h, issuer) = issuing(harness().await);
    let person = AttestingCredential::Interactive;
    for client in [
        None,
        Some(""),
        Some("aegis-cli"),
        Some("carbon-forge"),
        Some("zaru-client-system"),
        Some("zaru-client-2"),
    ] {
        let answer = at_the_route_from(&h, ExecutionId::new(), person, client).await;
        assert_names_the_page(&answer);
    }
    assert!(issuer.asked().is_empty());
}

#[tokio::test]
async fn a_run_and_a_machine_have_no_token_made() {
    let (h, issuer) = issuing(harness().await);
    let args = json!({ "issued_to": "laptop" });
    match h.call_as(h.execution, ISSUE, args).await.unwrap() {
        ToolInvocationResult::Direct(answer) => assert_names_the_page(&answer),
        other => panic!("{other:?}"),
    }
    let machine = AttestingCredential::Workload {
        profile: uuid::Uuid::new_v4(),
        binding: uuid::Uuid::new_v4(),
    };
    for (execution, credential) in [
        (h.execution, AttestingCredential::Interactive),
        (h.execution, AttestingCredential::Issued),
        (ExecutionId::new(), machine),
    ] {
        let answer = at_the_route(&h, execution, credential).await;
        assert!(!answer.to_string().contains(TOKEN), "{answer}");
    }
    assert!(issuer.asked().is_empty());
}

/// Where a node has the tool wait for a yes, nobody is asked about a call
/// that is refused after it.
#[tokio::test]
async fn nobody_is_asked_about_an_agents_call() {
    let requests = Arc::new(InMemoryToolApprovalRepository::new());
    let contract = ApprovalContract::default();
    let (h, issuer) = issuing(harness_gating("aegis.*", requests, contract, ISSUE).await);
    let token = h.session_for(ExecutionId::new()).await;
    let args = json!({ "issued_to": "laptop" });
    let answer = h.route_tool(&token, ISSUE, args, None).await;
    assert_names_the_page(&answer.unwrap());
    assert!(h.rows().await.is_empty());
    assert!(issuer.asked().is_empty());
}
