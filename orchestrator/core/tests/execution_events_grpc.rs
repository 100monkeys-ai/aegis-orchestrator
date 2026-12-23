// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `ExecutionEvents` on the platform listener (AEGIS ADR-170 D1–D3, ADR-171
//! D2 and its Update of 2026-12-19): the worker, with its platform
//! certificate, publishes a run's events; a repeat answers `repeated`, an
//! event ahead of the sequence is FAILED_PRECONDITION, a run of another
//! tenant is PERMISSION_DENIED, and any caller but the worker is refused.
//! Every event kind of the proto reaches the listener as its event type. The
//! platform CA's key is where `spec.platform.ca_key` names it, and nowhere
//! else.

use aegis_orchestrator_core::application::execution_events::ExecutionEventIntake;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::node_config::{PlatformCaKeyConfig, PlatformConfig};
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, Workflow, WorkflowExecution, WorkflowMetadata, WorkflowSpec,
    WorkflowState,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::platform_tls::ca::PlatformCa;
use aegis_orchestrator_core::infrastructure::platform_tls::listener::client_config;
use aegis_orchestrator_core::infrastructure::platform_tls::{
    open_ca, PlatformService, PlatformStartError, ServerIdentity,
};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryExecutionEventReceipts, InMemoryWorkflowExecutionRepository,
};
use aegis_orchestrator_core::infrastructure::TemporalEventListener;
use aegis_orchestrator_core::presentation::grpc::execution_events::{
    event_payload, ExecutionEventsService,
};
use aegis_orchestrator_core::presentation::grpc::platform_identity::{
    serve_platform, PlatformIdentityService, PlatformServices,
};
use aegis_orchestrator_proto::aegis::execution_events::v1::execution_events_client::ExecutionEventsClient;
use aegis_orchestrator_proto::aegis::execution_events::v1::publish_execution_event_request::Event;
use aegis_orchestrator_proto::aegis::execution_events::v1::{
    ContainerRunCompleted, ContainerRunFailed, ContainerRunStarted, HumanInputRequested,
    PublishExecutionEventRequest, RefinementApplied, SubworkflowCompleted, SubworkflowFailed,
    SubworkflowTriggered, WorkflowConcurrencyWaiting, WorkflowExecutionCancelled,
    WorkflowExecutionCompleted, WorkflowExecutionFailed, WorkflowExecutionStarted,
    WorkflowIterationCompleted, WorkflowIterationFailed, WorkflowIterationStarted,
    WorkflowStateEntered, WorkflowStateExited, WorkflowStateVisitLimitExceeded,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use tonic::transport::{Channel, Endpoint};

const EXECUTION: &str = "0b6f4c1e-8d2a-4f5b-9c3d-7e1a2b3c4d5e";

/// One of every kind and the event type the listener knows it by. A kind
/// added to the proto without a line here fails to build.
fn every_kind() -> Vec<(Event, &'static str)> {
    let kinds = vec![
        (
            Event::WorkflowExecutionStarted(WorkflowExecutionStarted {
                workflow_id: "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d".to_string(),
            }),
            "WorkflowExecutionStarted",
        ),
        (
            Event::WorkflowStateEntered(WorkflowStateEntered {
                state_name: "BUILD".to_string(),
            }),
            "WorkflowStateEntered",
        ),
        (
            Event::WorkflowStateExited(WorkflowStateExited {
                state_name: "BUILD".to_string(),
                output_json: r#"{"status":"success"}"#.to_string(),
            }),
            "WorkflowStateExited",
        ),
        (
            Event::WorkflowIterationStarted(WorkflowIterationStarted {
                iteration_number: 1,
            }),
            "WorkflowIterationStarted",
        ),
        (
            Event::WorkflowIterationCompleted(WorkflowIterationCompleted {
                iteration_number: 1,
                output_json: r#""done""#.to_string(),
            }),
            "WorkflowIterationCompleted",
        ),
        (
            Event::WorkflowIterationFailed(WorkflowIterationFailed {
                iteration_number: 1,
                error: "timed out".to_string(),
            }),
            "WorkflowIterationFailed",
        ),
        (
            Event::RefinementApplied(RefinementApplied {
                agent_id: "5c6d7e8f-9a0b-4c1d-8e2f-3a4b5c6d7e8f".to_string(),
                iteration_number: 2,
                code_diff: "the tests do not run".to_string(),
            }),
            "RefinementApplied",
        ),
        (
            Event::WorkflowStateVisitLimitExceeded(WorkflowStateVisitLimitExceeded {
                state_name: "RETRY".to_string(),
                max_visits: 5,
                actual_visits: 5,
            }),
            "WorkflowStateVisitLimitExceeded",
        ),
        (
            Event::WorkflowExecutionCompleted(WorkflowExecutionCompleted {
                final_blackboard_json: "{}".to_string(),
                final_output_json: None,
                artifacts: vec![],
                final_state: Some("END".to_string()),
                skipped_states: vec!["DEPLOY".to_string()],
            }),
            "WorkflowExecutionCompleted",
        ),
        (
            Event::WorkflowExecutionFailed(WorkflowExecutionFailed {
                error: "BUILD failed".to_string(),
                final_blackboard_json: None,
                final_output_json: None,
                final_state: None,
            }),
            "WorkflowExecutionFailed",
        ),
        (
            Event::WorkflowExecutionCancelled(WorkflowExecutionCancelled {
                reason: "superseded by 9d8c7b6a-5f4e-4d3c-8b2a-1f0e9d8c7b6a".to_string(),
                final_blackboard_json: None,
                final_state: None,
            }),
            "WorkflowExecutionCancelled",
        ),
        (
            Event::WorkflowConcurrencyWaiting(WorkflowConcurrencyWaiting {
                group: "deploy-production".to_string(),
                holder_execution_id: "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d".to_string(),
                state_name: None,
            }),
            "WorkflowConcurrencyWaiting",
        ),
        (
            Event::SubworkflowTriggered(SubworkflowTriggered {
                child_execution_id: "2b3c4d5e-6f7a-4b8c-9d0e-1f2a3b4c5d6e".to_string(),
                child_workflow_id: "3c4d5e6f-7a8b-4c9d-8e1f-2a3b4c5d6e7f".to_string(),
                mode: "blocking".to_string(),
                parent_state_name: "RELEASE".to_string(),
            }),
            "SubworkflowTriggered",
        ),
        (
            Event::SubworkflowCompleted(SubworkflowCompleted {
                child_execution_id: "2b3c4d5e-6f7a-4b8c-9d0e-1f2a3b4c5d6e".to_string(),
                result_key: "release".to_string(),
            }),
            "SubworkflowCompleted",
        ),
        (
            Event::SubworkflowFailed(SubworkflowFailed {
                child_execution_id: "2b3c4d5e-6f7a-4b8c-9d0e-1f2a3b4c5d6e".to_string(),
                error: "the child failed".to_string(),
            }),
            "SubworkflowFailed",
        ),
        (
            Event::HumanInputRequested(HumanInputRequested {
                state_name: "APPROVE".to_string(),
                prompt: "Deploy?".to_string(),
                default_response: None,
                responses: vec!["approve".to_string()],
                expires_at: Some("2026-12-20T21:04:05.123Z".to_string()),
            }),
            "HumanInputRequested",
        ),
        (
            Event::ContainerRunStarted(ContainerRunStarted {
                state_name: "TEST".to_string(),
                step_name: "unit".to_string(),
                image: "rust:1.98".to_string(),
            }),
            "ContainerRunStarted",
        ),
        (
            Event::ContainerRunCompleted(ContainerRunCompleted {
                state_name: "TEST".to_string(),
                step_name: "unit".to_string(),
                exit_code: 0,
                duration_ms: 1200,
            }),
            "ContainerRunCompleted",
        ),
        (
            Event::ContainerRunFailed(ContainerRunFailed {
                state_name: "TEST".to_string(),
                step_name: "unit".to_string(),
                exit_code: Some(101),
                error: "test failed".to_string(),
                duration_ms: 1200,
            }),
            "ContainerRunFailed",
        ),
    ];
    for (kind, _) in &kinds {
        match kind {
            Event::WorkflowExecutionStarted(_)
            | Event::WorkflowStateEntered(_)
            | Event::WorkflowStateExited(_)
            | Event::WorkflowIterationStarted(_)
            | Event::WorkflowIterationCompleted(_)
            | Event::WorkflowIterationFailed(_)
            | Event::RefinementApplied(_)
            | Event::WorkflowStateVisitLimitExceeded(_)
            | Event::WorkflowExecutionCompleted(_)
            | Event::WorkflowExecutionFailed(_)
            | Event::WorkflowExecutionCancelled(_)
            | Event::WorkflowConcurrencyWaiting(_)
            | Event::SubworkflowTriggered(_)
            | Event::SubworkflowCompleted(_)
            | Event::SubworkflowFailed(_)
            | Event::HumanInputRequested(_)
            | Event::ContainerRunStarted(_)
            | Event::ContainerRunCompleted(_)
            | Event::ContainerRunFailed(_) => {}
        }
    }
    kinds
}

fn request(sequence: u64, tenant: &str, event: Event) -> PublishExecutionEventRequest {
    PublishExecutionEventRequest {
        execution_id: EXECUTION.to_string(),
        tenant_id: tenant.to_string(),
        sequence,
        observed_at: "2026-12-19T21:04:05.123Z".to_string(),
        event: Some(event),
    }
}

#[test]
fn every_event_kind_reaches_the_listener_as_its_event_type() {
    for (index, (event, event_type)) in every_kind().into_iter().enumerate() {
        let payload = event_payload(&request(index as u64 + 1, "tenant-acme", event))
            .unwrap_or_else(|e| panic!("{event_type}: {e}"));
        assert_eq!(payload.event_type, event_type);
        assert_eq!(payload.execution_id, EXECUTION);
        assert_eq!(payload.temporal_sequence_number, index as i64 + 1);
        assert_eq!(payload.timestamp, "2026-12-19T21:04:05.123Z");
    }
}

#[test]
fn a_request_without_an_event_or_with_json_that_is_not_json_is_refused() {
    let mut empty = request(
        1,
        "tenant-acme",
        Event::WorkflowStateEntered(Default::default()),
    );
    empty.event = None;
    assert_eq!(
        event_payload(&empty).unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    let broken = request(
        1,
        "tenant-acme",
        Event::WorkflowStateExited(WorkflowStateExited {
            state_name: "BUILD".to_string(),
            output_json: "{not json".to_string(),
        }),
    );
    let refused = event_payload(&broken).unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    assert!(
        refused.message().contains("output_json"),
        "{}",
        refused.message()
    );
}

async fn channel(address: &str, ca: &PlatformCa, identity: Option<(&[u8], &str)>) -> Channel {
    let config = client_config(ca.root_der(), PlatformService::Orchestrator, identity).unwrap();
    let address = address.to_string();
    let connector = tower::service_fn(move |_uri: tonic::transport::Uri| {
        let config = config.clone();
        let address = address.clone();
        async move {
            let tcp = TcpStream::connect(address).await?;
            let tls = TlsConnector::from(config)
                .connect(ServerName::try_from("platform").unwrap(), tcp)
                .await?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
        }
    });
    Endpoint::from_static("http://platform")
        .connect_with_connector(connector)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_worker_publishes_over_the_platform_listener_and_no_one_else_does() {
    let tenant = TenantId::from_string("tenant-acme").unwrap();
    let mut states = HashMap::new();
    states.insert(
        StateName::new("BUILD").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "true".to_string(),
                env: HashMap::new(),
                workdir: None,
            },
            transitions: vec![],
            timeout: None,
            max_state_visits: None,
            outcome: Default::default(),
            needs: Vec::new(),
            concurrency: None,
            services: Vec::new(),
            artifacts: None,
            cache: None,
            environment: None,
        },
    );
    let workflow = Workflow::new(
        WorkflowMetadata {
            name: "over-mtls".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("BUILD").unwrap(),
            context: HashMap::new(),
            states,
            storage: Default::default(),
            max_total_transitions: None,
            timeout: None,
            default_schedule: None,
            repositories: None,
            profile: None,
            approvals: Vec::new(),
            network: None,
            concurrency: None,
        },
    )
    .unwrap();
    let execution_id = ExecutionId(uuid::Uuid::parse_str(EXECUTION).unwrap());
    let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    repo.save_for_tenant(
        &tenant,
        &WorkflowExecution::new(
            &workflow,
            execution_id,
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        ),
    )
    .await
    .unwrap();
    let bus = Arc::new(EventBus::new(64));
    let intake = Arc::new(ExecutionEventIntake::new(
        Arc::new(TemporalEventListener::new(bus.clone(), repo.clone())),
        repo.clone(),
        Arc::new(InMemoryExecutionEventReceipts::default()),
        bus,
    ));

    let dir = tempfile::tempdir().unwrap();
    let ca = Arc::new(
        open_ca(
            &PlatformCaKeyConfig::File {
                path: dir.path().join("platform-ca.key"),
            },
            None,
        )
        .await
        .unwrap(),
    );
    let identity = Arc::new(
        ServerIdentity::issue(ca.clone(), SystemTime::now())
            .await
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(serve_platform(
        listener,
        identity.clone(),
        PlatformServices {
            execution_events: Some(ExecutionEventsService::new(intake)),
            platform_identity: PlatformIdentityService::new(ca.clone(), None),
            service_attest: None,
        },
    ));

    let worker = ca
        .issue_with_new_key(PlatformService::TemporalWorker, SystemTime::now())
        .await
        .unwrap();
    let mut client = ExecutionEventsClient::new(
        channel(
            &address,
            &ca,
            Some((&worker.certificate.der, &worker.key_pem)),
        )
        .await,
    );
    let entered = |sequence| {
        request(
            sequence,
            "tenant-acme",
            Event::WorkflowStateEntered(WorkflowStateEntered {
                state_name: "BUILD".to_string(),
            }),
        )
    };

    let ahead = client.publish(entered(2)).await.unwrap_err();
    assert_eq!(ahead.code(), tonic::Code::FailedPrecondition);
    assert!(
        !client
            .publish(entered(1))
            .await
            .unwrap()
            .into_inner()
            .repeated
    );
    assert!(
        client
            .publish(entered(1))
            .await
            .unwrap()
            .into_inner()
            .repeated
    );

    let mut wrong_tenant = entered(2);
    wrong_tenant.tenant_id = "tenant-other".to_string();
    let refused = client.publish(wrong_tenant).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);

    let other = ca
        .issue_with_new_key(PlatformService::Orchestrator, SystemTime::now())
        .await
        .unwrap();
    let mut impostor = ExecutionEventsClient::new(
        channel(
            &address,
            &ca,
            Some((&other.certificate.der, &other.key_pem)),
        )
        .await,
    );
    let refused = impostor.publish(entered(2)).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        refused.message(),
        "ExecutionEvents refused: SAN spiffe://aegis/platform/orchestrator may not call it"
    );
    let mut anonymous = ExecutionEventsClient::new(channel(&address, &ca, None).await);
    assert_eq!(
        anonymous.publish(entered(2)).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    server.abort();
}

#[test]
fn spec_platform_names_where_the_ca_key_is() {
    let transit: PlatformConfig = serde_yaml::from_str(
        "ca_key: { source: transit }\nfirst_certificates: { source: token_review }",
    )
    .unwrap();
    assert_eq!(transit.port, 50057);
    assert_eq!(transit.ca_key, PlatformCaKeyConfig::Transit);

    let file: PlatformConfig = serde_yaml::from_str(
        "port: 50100\nca_key: { source: file, path: /app/data/platform-ca.key }\n\
         first_certificates: { source: token_review }",
    )
    .unwrap();
    assert_eq!(file.port, 50100);
    assert_eq!(
        file.ca_key,
        PlatformCaKeyConfig::File {
            path: "/app/data/platform-ca.key".into()
        }
    );

    assert!(serde_yaml::from_str::<PlatformConfig>(
        "port: 50057\nfirst_certificates: { source: token_review }"
    )
    .is_err());
    assert!(serde_yaml::from_str::<PlatformConfig>(
        "ca_key: { source: vault }\nfirst_certificates: { source: token_review }"
    )
    .is_err());
}

#[tokio::test]
async fn a_transit_ca_key_without_a_secrets_backend_stops_the_listener_and_says_why() {
    let refused = open_ca(&PlatformCaKeyConfig::Transit, None)
        .await
        .err()
        .expect("no fallback to a key file");
    assert!(matches!(refused, PlatformStartError::NoSecretsBackend));
    assert_eq!(
        refused.to_string(),
        "spec.platform.ca_key is transit, but spec.secrets.backend names no OpenBao: \
         the platform listener does not start"
    );
}
