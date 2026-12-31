// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-173, Update `retryable-2026-12-23`, X1: every refusal of
//! `POST /v1/seal/attest` carries a code and whether the same call can
//! succeed later, beside the status and sentence it always had.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use aegis_orchestrator_core::application::attestation_service::ContextNotEntitled;
use aegis_orchestrator_core::presentation::tenant_middleware::{
    KeyWorkspaceRefusal, TeamTenantRefusal,
};

use super::{
    attest_failure_response, attest_refusal, refusal_completed, workspace_not_chosen_response,
    AttestTenantError,
};
use crate::daemon::handlers::mcp_connections::connection_unconfirmed_response;

/// The status and body the route answers for `response`.
async fn answered(response: Response) -> (u16, Value) {
    let response = refusal_completed(response).await;
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn each_refusal_of_a_tenant_answers_its_code_and_keeps_its_sentence() {
    for (refusal, status, code, sentence) in [
        (
            AttestTenantError::Unauthenticated,
            401,
            "unauthenticated",
            "unauthorized",
        ),
        (
            AttestTenantError::ExecutionNotFound,
            404,
            "execution_not_found",
            "execution_not_found",
        ),
        (
            AttestTenantError::InvalidExecutionId,
            400,
            "invalid_execution_id",
            "invalid_request: invalid execution_id",
        ),
        (
            AttestTenantError::OperatorMissingTarget,
            400,
            "attest_target_missing",
            "bad_request: operators must specify tenant_id or execution_id",
        ),
        (
            AttestTenantError::TenantMismatch {
                expected: "a".to_string(),
                got: "b".to_string(),
            },
            403,
            "tenant_mismatch",
            "permission_denied: tenant mismatch (identity tenant: a, requested: b)",
        ),
    ] {
        assert_eq!(
            answered(refusal.into_response()).await,
            (
                status,
                json!({ "error": sentence, "code": code, "retryable": false })
            )
        );
    }
}

/// The refusals of the parts this route shares with others already name
/// themselves in `error`: that word is their code.
#[tokio::test]
async fn a_refusal_that_names_itself_in_error_has_that_code() {
    let key = TeamTenantRefusal::Key(KeyWorkspaceRefusal::Mismatch("your own".to_string()));
    for (response, status, code, passes) in [
        (key.into_response(), 403, "key_workspace_mismatch", false),
        (
            workspace_not_chosen_response("Choose one."),
            403,
            "connection_workspace_not_chosen",
            false,
        ),
        (
            connection_unconfirmed_response(),
            503,
            "connection_unconfirmed",
            true,
        ),
    ] {
        let (answered_status, body) = answered(response).await;
        assert_eq!(answered_status, status, "{body}");
        assert_eq!(body["error"], code, "{body}");
        assert_eq!(body["code"], code, "{body}");
        assert_eq!(body["retryable"], passes, "{body}");
        assert!(body["message"].is_string(), "{body}");
    }
}

/// A refusal in ADR-035's shape keeps its code where that shape has it.
#[tokio::test]
async fn a_refusal_in_the_seal_shape_keeps_its_shape() {
    let e = anyhow::Error::new(ContextNotEntitled {
        reason: "not that one".to_string(),
    });
    let (status, body) = answered(attest_failure_response(&e, "zaru-consumer")).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["protocol"], "seal/v1", "{body}");
    assert_eq!(body["error"]["code"], "CONTEXT_NOT_ALLOWED", "{body}");
    assert_eq!(body["retryable"], false, "{body}");
}

/// A failure with no cause of its own is not promised to pass.
#[tokio::test]
async fn any_other_failed_attestation_is_not_retryable() {
    let e = anyhow::anyhow!("the key is no key");
    assert_eq!(
        answered(attest_failure_response(&e, "zaru-consumer")).await,
        (
            401,
            json!({ "error": "the key is no key", "code": "attestation_failed", "retryable": false })
        )
    );
}

/// A binding that could not be read and a session that could not be recorded
/// can pass; a binding taken away cannot.
#[tokio::test]
async fn a_workloads_refusal_says_whether_it_can_pass() {
    for (code, passes) in [
        ("binding_unavailable", true),
        ("session_not_recorded", true),
        ("binding_withdrawn", false),
        ("tier_exceeded", false),
        ("workspace_mismatch", false),
    ] {
        let refusal = attest_refusal(StatusCode::SERVICE_UNAVAILABLE, code, "why");
        let (_, body) = answered(refusal).await;
        assert_eq!(
            body,
            json!({ "error": "why", "code": code, "retryable": passes })
        );
    }
}

/// An attested session's answer is left as it is.
#[tokio::test]
async fn an_attested_session_is_answered_as_before() {
    let answer = json!({ "status": "ok", "tenant": "t" });
    let response = (StatusCode::OK, axum::Json(answer.clone())).into_response();
    assert_eq!(answered(response).await, (200, answer));
}
