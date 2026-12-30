// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's issued SEAL session (AEGIS ADR-088 §A8, `AttestingCredential::
//! Issued`) is its run's own (aegis-architecture ITEM-316). A session whose
//! run's record cannot be read is refused before anything runs.
//!
//! A session of any other credential with no record is still a
//! conversation's, as before.

use super::approval_gate_tests::{
    harness, harness_workload, security_context, UNREADABLE_EXECUTION,
};
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::{AttestingCredential, EnvelopeVerifier, SealSessionError};
use crate::domain::seal_session_repository::SealSessionRepository;
use serde_json::{json, Value};

fn is_inactive(answer: &Result<serde_json::Value, SealSessionError>) -> bool {
    matches!(answer, Err(SealSessionError::SessionInactive(_)))
}

#[tokio::test]
async fn an_issued_session_whose_run_has_no_record_is_refused_before_anything_runs() {
    let h = harness().await;
    let token = h
        .session_by(ExecutionId::new(), AttestingCredential::Issued)
        .await;
    for meta in [
        None,
        Some(json!({ "profile": uuid::Uuid::new_v4().to_string() })),
    ] {
        let answer = h
            .route_tool(&token, "aegis.agent.list", json!({}), meta.clone())
            .await;
        assert!(
            is_inactive(&answer),
            "an issued session with no run record was served (meta {meta:?}): {answer:?}"
        );
    }
}

#[tokio::test]
async fn an_issued_session_of_a_recorded_run_is_not_refused_as_inactive() {
    let h = harness().await;
    let token = h.session_by(h.execution, AttestingCredential::Issued).await;
    let answer = h
        .route_tool(&token, "aegis.agent.list", json!({}), None)
        .await;
    assert!(
        !is_inactive(&answer),
        "a run's own issued session was refused as inactive: {answer:?}"
    );
}

#[tokio::test]
async fn a_session_of_another_credential_with_no_record_is_still_a_conversations() {
    let h = harness().await;
    for credential in [
        AttestingCredential::ApiKey { profile: None },
        AttestingCredential::Interactive,
    ] {
        let token = h.session_by(ExecutionId::new(), credential).await;
        let answer = h
            .route_tool(&token, "aegis.agent.list", json!({}), None)
            .await;
        assert!(
            !is_inactive(&answer),
            "a {credential:?} session with no record was refused as inactive: {answer:?}"
        );
    }
}

/// AEGIS ADR-164 W9: a call of a run's issued session acts for the workload
/// the run is recorded as, as a call of its inner loop does.
#[tokio::test]
async fn a_call_of_a_runs_issued_session_acts_for_the_runs_workload() {
    let h = harness().await;
    let token = format!("token-{}", uuid::Uuid::new_v4());
    let session = crate::domain::seal_session::SealSession::new(
        h.agent_id,
        h.workload_execution,
        vec![],
        token.clone(),
        security_context("aegis.*"),
        h.tenant.clone(),
    )
    .with_attesting_credential(AttestingCredential::Issued);
    h.sessions.save(session).await.unwrap();
    let answer = h
        .route_tool(&token, "aegis.task.execute", h.args("b-1"), None)
        .await;
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{answer:?}");
    assert_eq!(rows[0].workload_initiator, Some(harness_workload()));
}

/// A store error, not a missing record: the sentence a refused read carries.
fn is_unreadable(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(SealSessionError::InternalError(m)) if m.contains("could not be read"))
}

/// A context-tools listing request (`tools/list`) on `token`.
struct ListingEnvelope {
    token: crate::domain::secrets::SensitiveString,
    nonce: String,
}

impl EnvelopeVerifier for ListingEnvelope {
    fn security_token(&self) -> &crate::domain::secrets::SensitiveString {
        &self.token
    }
    fn verify_signature(&self, _: &[u8]) -> Result<(), SealSessionError> {
        Ok(())
    }
    fn extract_tool_name(&self) -> Option<String> {
        Some("tools/list".to_string())
    }
    fn extract_arguments(&self) -> Option<Value> {
        Some(json!({}))
    }
    fn replay_nonce(&self) -> String {
        self.nonce.clone()
    }
}

fn listing(token: &str) -> ListingEnvelope {
    ListingEnvelope {
        token: token.to_string().into(),
        nonce: uuid::Uuid::new_v4().to_string(),
    }
}

/// `POST /v1/seal/context-tools` refuses a session whose execution has a
/// record. A record that cannot be read is refused too, never listed as a
/// conversation's with the call's own choices of the person's bindings.
#[tokio::test]
async fn a_context_tools_listing_whose_run_cannot_be_read_is_refused() {
    let h = harness().await;
    let token = h
        .session_by(
            UNREADABLE_EXECUTION,
            AttestingCredential::ApiKey { profile: None },
        )
        .await;
    let answer = h
        .service
        .list_context_tools(&listing(&token), None)
        .await
        .map(|_| json!({}));
    assert!(
        is_unreadable(&answer),
        "a listing whose run record could not be read was answered: {answer:?}"
    );
}

#[tokio::test]
async fn a_conversations_context_tools_listing_is_not_refused_as_unreadable() {
    let h = harness().await;
    let token = h
        .session_by(
            ExecutionId::new(),
            AttestingCredential::ApiKey { profile: None },
        )
        .await;
    let answer = h
        .service
        .list_context_tools(&listing(&token), None)
        .await
        .map(|_| json!({}));
    assert!(
        !is_unreadable(&answer),
        "a conversation's listing was refused as unreadable: {answer:?}"
    );
}

/// A person's session whose execution record cannot be read is refused
/// before anything runs, never served as a conversation's call.
#[tokio::test]
async fn a_persons_call_whose_run_cannot_be_read_is_refused() {
    let h = harness().await;
    for credential in [
        AttestingCredential::ApiKey { profile: None },
        AttestingCredential::Interactive,
        AttestingCredential::Issued,
    ] {
        let token = h.session_by(UNREADABLE_EXECUTION, credential).await;
        let answer = h
            .route_tool(&token, "aegis.agent.list", json!({}), None)
            .await;
        assert!(
            is_unreadable(&answer),
            "a {credential:?} call whose run record could not be read was served: {answer:?}"
        );
    }
}

/// A session with no person reads the run's profiles at the profile check.
/// A record that cannot be read refuses the call there; it is not checked
/// against the call's own `_meta.profile`, or against none.
#[tokio::test]
async fn a_call_with_no_person_whose_run_cannot_be_read_is_refused_at_the_profile_check() {
    let h = harness().await;
    let token = format!("token-{}", uuid::Uuid::new_v4());
    let session = crate::domain::seal_session::SealSession::new(
        h.agent_id,
        UNREADABLE_EXECUTION,
        vec![],
        token.clone(),
        security_context("aegis.*"),
        h.tenant.clone(),
    )
    .with_attesting_credential(AttestingCredential::ApiKey { profile: None });
    h.sessions.save(session).await.unwrap();
    let answer = h
        .route_tool(&token, "aegis.agent.list", json!({}), None)
        .await;
    assert!(
        is_unreadable(&answer),
        "a call whose run record could not be read was served: {answer:?}"
    );
}
