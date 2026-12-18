// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Dispatch gateway and temporal events handlers.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use uuid::Uuid;

use aegis_orchestrator_core::application::dispatch_capability::{
    DispatchCapabilities, DISPATCH_TOKEN_HEADER,
};
use aegis_orchestrator_core::application::execution::ExecutionService;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::infrastructure::temporal_event_listener::{
    EventDeadlineExceeded, TEMPORAL_EVENT_DEADLINE,
};
use aegis_orchestrator_core::infrastructure::TemporalEventPayload;

use tracing::Instrument;

use crate::daemon::state::AppState;

/// Why a dispatch call is refused, if it is: it must name an execution this
/// process launched and carry that execution's token
/// (`X-Aegis-Dispatch-Token`, minted at launch and revoked when the
/// execution ends; `dispatch_capability`). A refusal is 401 and is logged
/// with the execution named, never the token.
pub(crate) fn dispatch_refusal(
    headers: &HeaderMap,
    message: &aegis_orchestrator_core::domain::dispatch::AgentMessage,
    registry: &DispatchCapabilities,
) -> Option<axum::response::Response> {
    use aegis_orchestrator_core::domain::dispatch::AgentMessage;
    let named = match message {
        AgentMessage::Generate { execution_id, .. }
        | AgentMessage::DispatchResult { execution_id, .. } => execution_id,
    };
    let token = headers
        .get(DISPATCH_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let accepted = Uuid::parse_str(named).ok().is_some_and(|id| {
        registry.verify(
            &aegis_orchestrator_core::domain::execution::ExecutionId(id),
            token,
        )
    });
    if accepted {
        return None;
    }
    tracing::warn!(
        execution_id = %named,
        token_present = !token.is_empty(),
        "dispatch_gateway refused: no live dispatch token for this execution"
    );
    Some(
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "dispatch_token_required",
                "message": "a dispatch call must carry its execution's X-Aegis-Dispatch-Token",
            })),
        )
            .into_response(),
    )
}

pub(crate) async fn dispatch_gateway_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(agent_msg): Json<aegis_orchestrator_core::domain::dispatch::AgentMessage>,
) -> axum::response::Response {
    use aegis_orchestrator_core::domain::dispatch::{AgentMessage, OrchestratorMessage};

    if let Some(refused) = dispatch_refusal(&headers, &agent_msg, DispatchCapabilities::global()) {
        return refused;
    }

    let started_at = std::time::Instant::now();

    let (exec_id_opt, iteration_number, prompt_opt, model_opt) = match &agent_msg {
        AgentMessage::Generate {
            execution_id,
            iteration_number,
            prompt,
            model_alias,
            ..
        } => (
            Uuid::parse_str(execution_id).ok(),
            *iteration_number,
            Some(prompt.clone()),
            Some(model_alias.clone()),
        ),
        AgentMessage::DispatchResult { execution_id, .. } => {
            (Uuid::parse_str(execution_id).ok(), 0, None, None)
        }
    };

    // Open a per-request span so every downstream tracing call (inner loop,
    // provider registry, HTTP adapter) carries `execution_id` + `iteration`.
    // Use `Instrument` (not `.entered()`) so the resulting future stays `Send`
    // and can be served by axum.
    let span = tracing::info_span!(
        "dispatch_gateway",
        execution_id = exec_id_opt
            .map(|u| u.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        iteration = iteration_number,
    );

    async move {

    tracing::info!(
        model_alias = model_opt.as_deref().unwrap_or("(none)"),
        kind = match &agent_msg {
            AgentMessage::Generate { .. } => "generate",
            AgentMessage::DispatchResult { .. } => "dispatch_result",
        },
        "dispatch_gateway request received"
    );

    // Resolve agent_id and initiating user identity from the execution record.
    let (agent_id, user_identity) = if let Some(exec_id) = exec_id_opt {
        let execution_id = aegis_orchestrator_core::domain::execution::ExecutionId(exec_id);
        if let Ok(exec) = state
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
        {
            let identity = exec.initiating_user_sub.as_ref().map(|sub| UserIdentity {
                sub: sub.clone(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: exec.tenant_id.clone(),
                },
            });
            (exec.agent_id, identity)
        } else {
            tracing::warn!("Could not find execution {} for LLM event", exec_id);
            (
                aegis_orchestrator_core::domain::agent::AgentId(Uuid::nil()),
                None,
            )
        }
    } else {
        (
            aegis_orchestrator_core::domain::agent::AgentId(Uuid::nil()),
            None,
        )
    };

    let result = state
        .inner_loop_service
        .handle_agent_message_with_identity(agent_msg, user_identity, None)
        .await;

    let elapsed_ms = started_at.elapsed().as_millis() as u64;
    match &result {
        Ok(OrchestratorMessage::Final { .. }) => {
            tracing::info!(outcome = "final", elapsed_ms, "dispatch_gateway returning")
        }
        Ok(OrchestratorMessage::Dispatch { .. }) => tracing::info!(
            outcome = "dispatch",
            elapsed_ms,
            "dispatch_gateway returning"
        ),
        Err(_) => tracing::info!(outcome = "error", elapsed_ms, "dispatch_gateway returning"),
    }

    // What the call leaves on the record: the final interaction and the
    // try's trajectory, or the typed model-call failure's event.
    match &result {
        Ok(OrchestratorMessage::Final {
            content,
            trajectory,
            ..
        }) => {
            // Every generation's `LlmInteraction` event is published by the
            // inner loop as it is made (AEGIS ADR-131 U34d); the final one is
            // also kept on the iteration's record here.
            if agent_id.0 != Uuid::nil() {
                if let (Some(exec_id), Some(prompt), Some(model_alias)) =
                    (exec_id_opt, prompt_opt, model_opt)
                {
                    let interaction = aegis_orchestrator_core::domain::execution::LlmInteraction {
                        provider: "orchestrator".to_string(),
                        model: model_alias.clone(),
                        prompt: prompt.clone(),
                        response: content.clone(),
                        timestamp: chrono::Utc::now(),
                    };
                    let _ = state
                        .execution_service
                        .record_llm_interaction(
                            aegis_orchestrator_core::domain::execution::ExecutionId(exec_id),
                            iteration_number,
                            interaction,
                        )
                        .await;

                    // Store the live trajectory from the inner loop directly — it already
                    // has correct statuses (succeeded/failed/dispatched) because
                    // InnerLoopService builds it in real time as tool calls complete.
                    if !trajectory.is_empty() {
                        let _ = state
                            .execution_service
                            .store_iteration_trajectory(
                                aegis_orchestrator_core::domain::execution::ExecutionId(exec_id),
                                iteration_number,
                                trajectory.clone(),
                            )
                            .await;
                    }
                }
            }
        }
        Ok(OrchestratorMessage::Dispatch { .. }) => {}
        Err(e) => {
            tracing::error!("Inner loop generation failed: {}", e);

            // If the underlying error is a typed `LLMError`, surface its
            // class as a structured `LlmCallFailed` execution event (so
            // parent agents reading the execution stream see the upstream
            // failure class without parsing strings); `gateway_answer`
            // surfaces it as the HTTP status.
            if let Some(failure) = llm_call_failure_parts(e) {
                let llm_err = failure.error;
                if agent_id.0 != Uuid::nil() {
                    if let (Some(exec_id), Some(model_alias)) = (exec_id_opt, model_opt.as_ref()) {
                        let error_class =
                            aegis_orchestrator_core::domain::events::LlmErrorClass::from(llm_err);
                        let event = aegis_orchestrator_core::domain::events::ExecutionEvent::LlmCallFailed {
                            execution_id: aegis_orchestrator_core::domain::execution::ExecutionId(
                                exec_id,
                            ),
                            agent_id,
                            iteration_number,
                            provider: "orchestrator".to_string(),
                            model: model_alias.clone(),
                            error_class,
                            message: llm_err.to_string(),
                            // The registry's own report where it gave one
                            // (AEGIS ADR-130, Update of 2026-10-05, D10);
                            // otherwise 0, which consumers treat as N/A.
                            attempts: failure.attempts,
                            elapsed_ms: failure.elapsed_ms,
                            fallback_attempted: failure.fallback_attempted,
                            timestamp: chrono::Utc::now(),
                        };
                        state.event_bus.publish_execution_event(event);
                    }
                }
            }
        }
    }

    let (status, body) = gateway_answer(&result);
    (status, Json(body)).into_response()

    }
    .instrument(span)
    .await
}

/// The gateway's answer to the agent's bootstrap for the inner loop's
/// result: a final answer, including one the loop wrote itself when it ended
/// the try (AEGIS ADR-141, Update of 2026-10-15,
/// `try-end-answers-from-facts`), is 200 with its content; a dispatch is 200
/// with the action; a typed model-call failure carries its class as the
/// status; any other error is 500.
fn gateway_answer(
    result: &anyhow::Result<aegis_orchestrator_core::domain::dispatch::OrchestratorMessage>,
) -> (StatusCode, serde_json::Value) {
    use aegis_orchestrator_core::domain::dispatch::OrchestratorMessage;
    match result {
        Ok(OrchestratorMessage::Final {
            content,
            tool_calls_executed,
            ..
        }) => (
            StatusCode::OK,
            serde_json::json!({
                "content": content,
                "tool_calls_executed": tool_calls_executed,
            }),
        ),
        // Respond with the dispatch action so bootstrap.py can execute it
        Ok(dispatch @ OrchestratorMessage::Dispatch { .. }) => (
            StatusCode::OK,
            serde_json::to_value(dispatch)
                .unwrap_or_else(|_| serde_json::json!({"error": "dispatch serialization failed"})),
        ),
        Err(e) => match llm_call_failure_parts(e) {
            Some(failure) => {
                let (status, tag) = llm_error_to_status(failure.error);
                (
                    status,
                    serde_json::json!({
                        "error": format!("{tag}: {}", failure.sentence)
                    }),
                )
            }
            None => (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": e.to_string()}),
            ),
        },
    }
}

/// What the gateway reports of a failed model call: the typed error (its raw
/// text goes into the event), the registry's attempts, elapsed time and
/// whether the fallback was sent, and the sentence the client receives
/// (AEGIS ADR-130, Update of 2026-10-05, D10).
struct LlmCallFailureParts<'a> {
    error: &'a aegis_orchestrator_core::domain::llm::LLMError,
    attempts: u32,
    elapsed_ms: u64,
    fallback_attempted: bool,
    sentence: String,
}

fn llm_call_failure_parts(e: &anyhow::Error) -> Option<LlmCallFailureParts<'_>> {
    use aegis_orchestrator_core::infrastructure::llm::registry::ModelCallFailure;
    if let Some(f) = e.downcast_ref::<ModelCallFailure>() {
        return Some(LlmCallFailureParts {
            error: &f.error,
            attempts: f.attempts(),
            elapsed_ms: f.elapsed_ms(),
            fallback_attempted: f.fallback_attempted(),
            sentence: f.client_sentence(),
        });
    }
    e.downcast_ref::<aegis_orchestrator_core::domain::llm::LLMError>()
        .map(|error| LlmCallFailureParts {
            error,
            attempts: 0,
            elapsed_ms: 0,
            fallback_attempted: false,
            sentence: error.to_string(),
        })
}

/// Map an `LLMError` variant to a precise HTTP status + a short tag suitable
/// for inclusion in the JSON `error` body. Tags are stable identifiers that
/// downstream consumers (bootstrap.py stderr, SDK clients, log indexers) can
/// match against without parsing the upstream error message.
fn llm_error_to_status(
    e: &aegis_orchestrator_core::domain::llm::LLMError,
) -> (StatusCode, &'static str) {
    use aegis_orchestrator_core::domain::llm::LLMError;
    match e {
        LLMError::Authentication(_) => (StatusCode::BAD_GATEWAY, "upstream_authentication"),
        LLMError::RateLimit(_) => (StatusCode::TOO_MANY_REQUESTS, "upstream_rate_limit"),
        LLMError::ModelNotFound(_) => (StatusCode::BAD_GATEWAY, "upstream_model_not_found"),
        LLMError::InvalidInput(_) => (StatusCode::BAD_GATEWAY, "upstream_invalid_input"),
        LLMError::ServiceUnavailable(_) => {
            (StatusCode::SERVICE_UNAVAILABLE, "upstream_unavailable")
        }
        LLMError::Network(_) => (StatusCode::BAD_GATEWAY, "upstream_network"),
        LLMError::Provider(_) => (StatusCode::BAD_GATEWAY, "upstream_provider"),
    }
}

/// POST /v1/temporal-events - Receive events from Temporal worker
pub(crate) async fn temporal_events_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<TemporalEventPayload>,
) -> impl IntoResponse {
    // Authenticate via Bearer JWT from the aegis-temporal-worker service account.
    let auth_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());

    let token = match auth_header.and_then(|h| h.strip_prefix("Bearer ")) {
        Some(t) => t,
        None => {
            tracing::warn!("temporal-events: missing or malformed Authorization header");
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let iam = match state.iam_service.as_ref() {
        Some(svc) => svc,
        None => {
            tracing::error!(
                "temporal-events: IAM service not configured; cannot authenticate request"
            );
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "Unauthorized"})),
            )
                .into_response();
        }
    };

    match iam.validate_token(token).await {
        Ok(validated) => match &validated.identity.identity_kind {
            IdentityKind::ServiceAccount { client_id } if client_id == "aegis-temporal-worker" => {}
            other => {
                tracing::warn!(
                    identity_kind = ?other,
                    "temporal-events: token is valid but not from aegis-temporal-worker"
                );
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "Unauthorized"})),
                )
                    .into_response();
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, "temporal-events: JWT validation failed");
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "Unauthorized"})),
            )
                .into_response();
        }
    }

    let event_type = payload.event_type.clone();
    let execution_id = payload.execution_id.clone();
    let sequence = payload.temporal_sequence_number;
    tracing::info!(
        %event_type,
        %execution_id,
        sequence,
        "temporal-events: received"
    );
    let started = std::time::Instant::now();
    let handled = state
        .temporal_event_listener
        .handle_event_within(payload, TEMPORAL_EVENT_DEADLINE)
        .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match handled {
        Ok(execution_id) => {
            tracing::info!(
                %event_type,
                %execution_id,
                sequence,
                elapsed_ms,
                "temporal-events: handled"
            );
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "execution_id": execution_id,
                    "status": "received"
                })),
            )
                .into_response()
        }
        Err(e) if e.downcast_ref::<EventDeadlineExceeded>().is_some() => {
            tracing::error!(
                %event_type,
                %execution_id,
                sequence,
                elapsed_ms,
                error = %e,
                "temporal-events: handling did not finish by its deadline; the worker retries"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": format!("Failed to process event: {e}")
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::warn!(
                %event_type,
                %execution_id,
                sequence,
                elapsed_ms,
                error = format!("{e:#}"),
                "temporal-events: event refused"
            );
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Failed to process event: {}", e)
                })),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::llm::LLMError;

    #[test]
    fn llm_error_to_status_authentication() {
        let (status, tag) = llm_error_to_status(&LLMError::Authentication("x".into()));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(tag, "upstream_authentication");
    }

    #[test]
    fn llm_error_to_status_rate_limit() {
        let (status, tag) = llm_error_to_status(&LLMError::RateLimit(None));
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(tag, "upstream_rate_limit");
    }

    #[test]
    fn llm_error_to_status_model_not_found() {
        let (status, tag) = llm_error_to_status(&LLMError::ModelNotFound("x".into()));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(tag, "upstream_model_not_found");
    }

    #[test]
    fn llm_error_to_status_invalid_input() {
        let (status, tag) = llm_error_to_status(&LLMError::InvalidInput("x".into()));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(tag, "upstream_invalid_input");
    }

    #[test]
    fn llm_error_to_status_service_unavailable() {
        let (status, tag) = llm_error_to_status(&LLMError::ServiceUnavailable("x".into()));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(tag, "upstream_unavailable");
    }

    #[test]
    fn llm_error_to_status_network() {
        let (status, tag) = llm_error_to_status(&LLMError::Network("x".into()));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(tag, "upstream_network");
    }

    #[test]
    fn llm_error_to_status_provider() {
        let (status, tag) = llm_error_to_status(&LLMError::Provider("x".into()));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(tag, "upstream_provider");
    }

    /// The inner loop's failure reaches the gateway as a `ModelCallFailure`:
    /// its report goes into the event and its one sentence to the client,
    /// the raw error into the event's message (AEGIS ADR-130, Update of
    /// 2026-10-05, D10).
    #[test]
    fn llm_call_failure_parts_carry_the_registrys_report_and_sentence() {
        use aegis_orchestrator_core::domain::llm::LLMError;
        use aegis_orchestrator_core::infrastructure::llm::registry::{
            CallReport, FallbackOutcome, FallbackReport, ModelCallFailure, PrimaryFailure,
        };
        let failure = ModelCallFailure {
            error: LLMError::Network("raw detail".to_string()),
            report: Some(Box::new(CallReport {
                alias: "smart".to_string(),
                model: "m-smart".to_string(),
                attempts: 2,
                elapsed_ms: 120_000,
                primary: PrimaryFailure::Silent { secs: 120 },
                fallback: Some(FallbackReport {
                    alias: "coder".to_string(),
                    model: "m-coder".to_string(),
                    outcome: FallbackOutcome::Silent { secs: 78 },
                }),
            })),
        };
        let e = anyhow::Error::new(failure);
        let parts = llm_call_failure_parts(&e).expect("a model call failure");
        assert_eq!(parts.attempts, 2);
        assert_eq!(parts.elapsed_ms, 120_000);
        assert!(parts.fallback_attempted);
        assert_eq!(parts.error.to_string(), "Network error: raw detail");
        assert_eq!(
            parts.sentence,
            "The model on alias 'smart' (m-smart) gave no answer within 120 s; its fallback 'coder' (m-coder) was tried and gave no answer within 78 s."
        );
    }

    /// With no fallback configured the inner loop's failure carries no
    /// report: the event and the client's error read as before.
    #[test]
    fn llm_call_failure_parts_without_a_report_read_as_before() {
        use aegis_orchestrator_core::domain::llm::LLMError;
        use aegis_orchestrator_core::infrastructure::llm::registry::ModelCallFailure;
        let e = anyhow::Error::new(ModelCallFailure {
            error: LLMError::Network("model call on alias 'smart' gave no answer within the agent's llm_timeout_seconds (120 s)".to_string()),
            report: None,
        });
        let parts = llm_call_failure_parts(&e).expect("a model call failure");
        assert_eq!(
            (parts.attempts, parts.elapsed_ms, parts.fallback_attempted),
            (0, 0, false)
        );
        assert_eq!(
            parts.sentence,
            "Network error: model call on alias 'smart' gave no answer within the agent's llm_timeout_seconds (120 s)"
        );
    }

    /// AEGIS ADR-141, Update of 2026-10-15 (`try-end-answers-from-facts`),
    /// clause 2, a guard: the answer the inner loop writes when it ends a try
    /// is a final answer, and the gateway answers it 200 with its content,
    /// never 500; an untyped error, the form that end took before, is 500.
    #[test]
    fn a_loop_ended_try_answers_200_with_its_content() {
        use aegis_orchestrator_core::domain::dispatch::OrchestratorMessage;
        let ended: anyhow::Result<OrchestratorMessage> = Ok(OrchestratorMessage::Final {
            content: "No file was written or changed in this try.".to_string(),
            tool_calls_executed: 3,
            conversation: Vec::new(),
            trajectory: Vec::new(),
        });
        assert_eq!(
            gateway_answer(&ended),
            (
                StatusCode::OK,
                serde_json::json!({
                    "content": "No file was written or changed in this try.",
                    "tool_calls_executed": 3,
                })
            )
        );
        let untyped: anyhow::Result<OrchestratorMessage> = Err(anyhow::anyhow!(
            "[AEGIS] cmd.run was not run: this try's time is up. The try ends here."
        ));
        assert_eq!(
            gateway_answer(&untyped).0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    fn generate(execution_id: &str) -> aegis_orchestrator_core::domain::dispatch::AgentMessage {
        serde_json::from_value(serde_json::json!({
            "type": "generate",
            "agent_id": "",
            "execution_id": execution_id,
            "iteration_number": 1,
            "model_alias": "default",
            "prompt": "hello",
            "messages": [],
        }))
        .expect("a generate message")
    }

    fn with_token(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(DISPATCH_TOKEN_HEADER, token.parse().unwrap());
        h
    }

    /// A dispatch call is served only with its execution's live token: none,
    /// a guess, another execution's, one for an execution never launched,
    /// or one revoked when its execution ended, is 401.
    #[test]
    fn a_dispatch_call_without_its_executions_token_is_refused() {
        use aegis_orchestrator_core::domain::execution::ExecutionId;
        let registry: &'static DispatchCapabilities = Box::leak(Box::default());
        let a = ExecutionId::new();
        let b = ExecutionId::new();
        let grant_a = registry.mint(a);
        let grant_b = registry.mint(b);
        let named_a = generate(&a.0.to_string());

        assert!(dispatch_refusal(&with_token(grant_a.token()), &named_a, registry).is_none());
        for (headers, why) in [
            (HeaderMap::new(), "no token"),
            (with_token("guess"), "a guess"),
            (with_token(grant_b.token()), "another execution's token"),
        ] {
            let refused = dispatch_refusal(&headers, &named_a, registry).expect(why);
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{why}");
        }
        let never = generate(&ExecutionId::new().0.to_string());
        assert!(dispatch_refusal(&with_token(grant_a.token()), &never, registry).is_some());
        assert!(dispatch_refusal(
            &with_token(grant_a.token()),
            &generate("not-a-uuid"),
            registry
        )
        .is_some());

        let token = grant_a.token().to_string();
        drop(grant_a);
        assert!(
            dispatch_refusal(&with_token(&token), &named_a, registry).is_some(),
            "a token outlived its execution"
        );
    }
}
