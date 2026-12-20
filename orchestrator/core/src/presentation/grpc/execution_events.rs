// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # `ExecutionEvents` on the platform listener (AEGIS ADR-170, ADR-171)
//!
//! The temporal worker publishes a run's events here, over mutual TLS with
//! its platform certificate. Each call is authorised by the caller's SAN
//! ([`authorize`]: only `temporal-worker`), converted into the listener's
//! event, and applied once by [`ExecutionEventIntake`]. Refusals answer as
//! gRPC codes the worker acts on: FAILED_PRECONDITION and UNAVAILABLE are
//! retried, INVALID_ARGUMENT, NOT_FOUND and PERMISSION_DENIED are not.

use std::sync::Arc;

use aegis_orchestrator_proto::aegis::execution_events::v1::execution_events_server::{
    ExecutionEvents, ExecutionEventsServer,
};
use aegis_orchestrator_proto::aegis::execution_events::v1::publish_execution_event_request::Event;
use aegis_orchestrator_proto::aegis::execution_events::v1::{
    OutputStream as ProtoStream, PublishContainerRunOutputRequest, PublishExecutionEventRequest,
    PublishExecutionEventResponse,
};
use tokio::net::TcpListener;
use tonic::{Request, Response, Status};

use crate::application::execution_events::{Applied, ExecutionEventIntake, IntakeError};
use crate::domain::execution_event_receipt::{OutputChunk, OutputStream};
use crate::infrastructure::platform_tls::{authorize, listener, PlatformRpc, ServerIdentity};
use crate::infrastructure::temporal_event_listener::TemporalEventPayload;

fn json(field: &str, text: &str) -> Result<serde_json::Value, Status> {
    serde_json::from_str(text)
        .map_err(|e| Status::invalid_argument(format!("{field} is not JSON: {e}")))
}

fn optional_json(field: &str, text: &Option<String>) -> Result<Option<serde_json::Value>, Status> {
    text.as_deref().map(|text| json(field, text)).transpose()
}

fn iteration(number: u32) -> Result<u8, Status> {
    u8::try_from(number)
        .map_err(|_| Status::invalid_argument(format!("iteration_number {number} is over 255")))
}

/// The listener's event for one request. Every kind of the proto has its
/// arm: a kind added without one does not build.
pub fn event_payload(
    request: &PublishExecutionEventRequest,
) -> Result<TemporalEventPayload, Status> {
    let event = request
        .event
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("the request carries no event"))?;
    let mut payload = TemporalEventPayload {
        execution_id: request.execution_id.clone(),
        temporal_sequence_number: i64::try_from(request.sequence)
            .map_err(|_| Status::invalid_argument("sequence is out of range"))?,
        timestamp: request.observed_at.clone(),
        tenant_id: Some(request.tenant_id.clone()),
        ..Default::default()
    };
    payload.event_type = match event {
        Event::WorkflowExecutionStarted(e) => {
            payload.workflow_id = Some(e.workflow_id.clone());
            "WorkflowExecutionStarted"
        }
        Event::WorkflowStateEntered(e) => {
            payload.state_name = Some(e.state_name.clone());
            "WorkflowStateEntered"
        }
        Event::WorkflowStateExited(e) => {
            payload.state_name = Some(e.state_name.clone());
            payload.output = Some(json("output_json", &e.output_json)?);
            "WorkflowStateExited"
        }
        Event::WorkflowIterationStarted(e) => {
            payload.iteration_number = Some(iteration(e.iteration_number)?);
            "WorkflowIterationStarted"
        }
        Event::WorkflowIterationCompleted(e) => {
            payload.iteration_number = Some(iteration(e.iteration_number)?);
            payload.output = Some(json("output_json", &e.output_json)?);
            "WorkflowIterationCompleted"
        }
        Event::WorkflowIterationFailed(e) => {
            payload.iteration_number = Some(iteration(e.iteration_number)?);
            payload.error = Some(e.error.clone());
            "WorkflowIterationFailed"
        }
        Event::RefinementApplied(e) => {
            payload.agent_id = Some(e.agent_id.clone());
            payload.iteration_number = Some(iteration(e.iteration_number)?);
            payload.code_diff = Some(serde_json::Value::String(e.code_diff.clone()));
            "RefinementApplied"
        }
        Event::WorkflowStateVisitLimitExceeded(e) => {
            payload.state_name = Some(e.state_name.clone());
            payload.max_visits = Some(e.max_visits);
            payload.actual_visits = Some(e.actual_visits);
            "WorkflowStateVisitLimitExceeded"
        }
        Event::WorkflowExecutionCompleted(e) => {
            payload.final_blackboard =
                Some(json("final_blackboard_json", &e.final_blackboard_json)?);
            payload.final_output = optional_json("final_output_json", &e.final_output_json)?;
            payload.artifacts = Some(e.artifacts.clone()).filter(|a| !a.is_empty());
            payload.state_name = e.final_state.clone();
            payload.skipped_states = e.skipped_states.clone();
            "WorkflowExecutionCompleted"
        }
        Event::WorkflowExecutionFailed(e) => {
            payload.error = Some(e.error.clone());
            payload.final_blackboard =
                optional_json("final_blackboard_json", &e.final_blackboard_json)?;
            payload.final_output = optional_json("final_output_json", &e.final_output_json)?;
            payload.state_name = e.final_state.clone();
            "WorkflowExecutionFailed"
        }
        Event::WorkflowExecutionCancelled(e) => {
            payload.error = Some(e.reason.clone());
            payload.final_blackboard =
                optional_json("final_blackboard_json", &e.final_blackboard_json)?;
            payload.state_name = e.final_state.clone();
            "WorkflowExecutionCancelled"
        }
        Event::WorkflowConcurrencyWaiting(e) => {
            payload.group = Some(e.group.clone());
            payload.holder_execution_id = Some(e.holder_execution_id.clone());
            payload.state_name = e.state_name.clone();
            "WorkflowConcurrencyWaiting"
        }
        Event::SubworkflowTriggered(e) => {
            payload.child_execution_id = Some(e.child_execution_id.clone());
            payload.child_workflow_id = Some(e.child_workflow_id.clone());
            payload.mode = Some(e.mode.clone());
            payload.parent_state_name = Some(e.parent_state_name.clone());
            "SubworkflowTriggered"
        }
        Event::SubworkflowCompleted(e) => {
            payload.child_execution_id = Some(e.child_execution_id.clone());
            payload.result_key = Some(e.result_key.clone());
            "SubworkflowCompleted"
        }
        Event::SubworkflowFailed(e) => {
            payload.child_execution_id = Some(e.child_execution_id.clone());
            payload.error = Some(e.error.clone());
            "SubworkflowFailed"
        }
        Event::HumanInputRequested(e) => {
            payload.state_name = Some(e.state_name.clone());
            payload.prompt = Some(e.prompt.clone());
            payload.default_response = e.default_response.clone();
            payload.responses = e.responses.clone();
            payload.expires_at = e.expires_at.clone();
            "HumanInputRequested"
        }
        Event::ContainerRunStarted(e) => {
            payload.state_name = Some(e.state_name.clone());
            payload.name = Some(e.step_name.clone());
            payload.image = Some(e.image.clone());
            "ContainerRunStarted"
        }
        Event::ContainerRunCompleted(e) => {
            payload.state_name = Some(e.state_name.clone());
            payload.name = Some(e.step_name.clone());
            payload.exit_code = Some(e.exit_code);
            payload.duration_ms = Some(e.duration_ms);
            "ContainerRunCompleted"
        }
        Event::ContainerRunFailed(e) => {
            payload.state_name = Some(e.state_name.clone());
            payload.name = Some(e.step_name.clone());
            payload.exit_code = e.exit_code;
            payload.error = Some(e.error.clone());
            payload.duration_ms = Some(e.duration_ms);
            "ContainerRunFailed"
        }
    }
    .to_string();
    Ok(payload)
}

fn status(error: IntakeError) -> Status {
    let message = error.to_string();
    match error {
        IntakeError::NotARunId(_) | IntakeError::NotASequence(_) | IntakeError::Refused(_) => {
            Status::invalid_argument(message)
        }
        IntakeError::UnknownExecution(_) => Status::not_found(message),
        IntakeError::NotTheTenants { .. } => Status::permission_denied(message),
        IntakeError::Ahead { .. } => Status::failed_precondition(message),
        IntakeError::InFlight { .. } | IntakeError::DeadlineExceeded(_) | IntakeError::Store(_) => {
            Status::unavailable(message)
        }
    }
}

fn answer(applied: Applied) -> Response<PublishExecutionEventResponse> {
    Response::new(PublishExecutionEventResponse {
        repeated: applied == Applied::Repeated,
    })
}

pub struct ExecutionEventsService {
    intake: Arc<ExecutionEventIntake>,
}

impl ExecutionEventsService {
    pub fn new(intake: Arc<ExecutionEventIntake>) -> Self {
        Self { intake }
    }
}

#[tonic::async_trait]
impl ExecutionEvents for ExecutionEventsService {
    async fn publish(
        &self,
        request: Request<PublishExecutionEventRequest>,
    ) -> Result<Response<PublishExecutionEventResponse>, Status> {
        authorize(PlatformRpc::ExecutionEvents, &request)?;
        let request = request.into_inner();
        let payload = event_payload(&request)?;
        self.intake
            .publish(&request.tenant_id, payload)
            .await
            .map(answer)
            .map_err(status)
    }

    async fn publish_output(
        &self,
        request: Request<PublishContainerRunOutputRequest>,
    ) -> Result<Response<PublishExecutionEventResponse>, Status> {
        authorize(PlatformRpc::ExecutionEvents, &request)?;
        let request = request.into_inner();
        let output = request
            .output
            .ok_or_else(|| Status::invalid_argument("the request carries no output"))?;
        let stream = match ProtoStream::try_from(output.stream) {
            Ok(ProtoStream::Stdout) => OutputStream::Stdout,
            Ok(ProtoStream::Stderr) => OutputStream::Stderr,
            _ => {
                return Err(Status::invalid_argument(
                    "stream is neither stdout nor stderr",
                ))
            }
        };
        if output.visit == 0 || output.attempt == 0 || output.sequence == 0 {
            return Err(Status::invalid_argument(
                "visit, attempt and sequence start at 1",
            ));
        }
        self.intake
            .publish_output(
                &request.tenant_id,
                &request.execution_id,
                OutputChunk {
                    state_name: output.state_name,
                    visit: output.visit,
                    step_name: output.step_name,
                    attempt: output.attempt,
                    stream,
                    sequence: output.sequence,
                    data: output.data,
                },
            )
            .await
            .map(answer)
            .map_err(status)
    }
}

/// Serve the platform services on `tcp`, over mutual TLS with the
/// orchestrator's platform certificate, which renews itself in place.
pub async fn serve_platform(
    tcp: TcpListener,
    identity: Arc<ServerIdentity>,
    execution_events: ExecutionEventsService,
) -> anyhow::Result<()> {
    let config = identity
        .server_config()
        .map_err(|e| anyhow::anyhow!("the platform listener's TLS configuration: {e}"))?;
    tonic::transport::Server::builder()
        .add_service(ExecutionEventsServer::new(execution_events))
        .serve_with_incoming(listener::incoming(tcp, config))
        .await
        .map_err(|e| anyhow::anyhow!("the platform listener stopped: {e}"))
}
