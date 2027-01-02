// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres contract test for `ExecutionEvents`' receipts (AEGIS ADR-170 D2,
//! CLAUSE-973) and the events they guard. Each test runs every migration in
//! a PostgreSQL database of its own, reached through PgBouncer in transaction
//! mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL`;
//! without them it does nothing and says so, and in CI it fails).

use aegis_orchestrator_core::application::execution_events::{
    Applied, ExecutionEventIntake, IntakeError,
};
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::execution_event_receipt::{
    Claim, ExecutionEventReceipts, OutputChunk, OutputStream,
};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
    WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution_event_receipts::PostgresExecutionEventReceipts;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::{TemporalEventListener, TemporalEventPayload};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const STALE: Duration = Duration::from_secs(40);

fn chunk(sequence: u64) -> OutputChunk {
    OutputChunk {
        state_name: "TEST".to_string(),
        visit: 1,
        step_name: "test (linux, 1.98)".to_string(),
        attempt: 1,
        stream: OutputStream::Stdout,
        sequence,
        data: b"running 12 tests".to_vec(),
    }
}

#[tokio::test]
async fn a_sequence_is_claimed_once_applied_once_and_never_ahead_of_its_predecessor() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let receipts = PostgresExecutionEventReceipts::new(db.pool.clone());
    let run = ExecutionId::new();

    assert_eq!(receipts.claim(run, 2, STALE).await.unwrap(), Claim::Ahead);
    assert_eq!(receipts.claim(run, 1, STALE).await.unwrap(), Claim::Claimed);
    // Claimed, not yet applied: its successor still waits, and a second
    // caller of the same sequence is told it is in flight.
    assert_eq!(receipts.claim(run, 2, STALE).await.unwrap(), Claim::Ahead);
    assert_eq!(
        receipts.claim(run, 1, STALE).await.unwrap(),
        Claim::InFlight
    );

    receipts.applied(run, 1).await.unwrap();
    assert_eq!(receipts.claim(run, 1, STALE).await.unwrap(), Claim::Applied);
    assert_eq!(receipts.claim(run, 2, STALE).await.unwrap(), Claim::Claimed);

    // A failed apply gives the sequence back, to be claimed again.
    receipts.release(run, 2).await.unwrap();
    assert_eq!(receipts.claim(run, 2, STALE).await.unwrap(), Claim::Claimed);

    // A claim older than the stale bound, left by a process that died
    // mid-apply, is taken over.
    assert_eq!(
        receipts.claim(run, 2, Duration::ZERO).await.unwrap(),
        Claim::Claimed
    );

    // Another run's sequence 1 is its own.
    assert_eq!(
        receipts.claim(ExecutionId::new(), 1, STALE).await.unwrap(),
        Claim::Claimed
    );

    assert!(receipts.receive_output(run, &chunk(1)).await.unwrap());
    assert!(!receipts.receive_output(run, &chunk(1)).await.unwrap());
    let mut retried = chunk(1);
    retried.attempt = 2;
    assert!(
        receipts.receive_output(run, &retried).await.unwrap(),
        "a retried step's chunks are new chunks"
    );
    db.drop().await;
}

fn state(target: Option<&str>) -> WorkflowState {
    WorkflowState {
        kind: StateKind::System {
            command: "true".to_string(),
            env: HashMap::new(),
            workdir: None,
        },
        transitions: target
            .map(|target| {
                vec![TransitionRule {
                    condition: TransitionCondition::Always,
                    target: StateName::new(target).unwrap(),
                    feedback: None,
                }]
            })
            .unwrap_or_default(),
        timeout: None,
        max_state_visits: None,
        outcome: Default::default(),
        needs: Vec::new(),
        concurrency: None,
        services: Vec::new(),
        artifacts: None,
        cache: None,
        environment: None,
    }
}

fn workflow() -> Workflow {
    let mut states = HashMap::new();
    states.insert(StateName::new("DEPLOY").unwrap(), state(Some("END")));
    states.insert(StateName::new("END").unwrap(), state(None));
    Workflow::new(
        WorkflowMetadata {
            name: "deploy".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("DEPLOY").unwrap(),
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
            carbon_forge: None,
        },
    )
    .unwrap()
}

fn payload(
    execution: ExecutionId,
    sequence: i64,
    event_type: &str,
    extra: serde_json::Value,
) -> TemporalEventPayload {
    let mut body = serde_json::json!({
        "event_type": event_type,
        "execution_id": execution.to_string(),
        "temporal_sequence_number": sequence,
        "timestamp": "2026-12-19T21:04:05.123Z",
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    serde_json::from_value(body).unwrap()
}

/// A run on record in `pool`, and the intake of its events.
async fn a_recorded_run(
    pool: &sqlx::PgPool,
) -> (
    TenantId,
    WorkflowExecution,
    Arc<PostgresWorkflowExecutionRepository>,
    ExecutionEventIntake,
) {
    let tenant = TenantId::from_string("tenant-deploys").unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .unwrap();
    let workflow = workflow();
    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&tenant, &workflow)
        .await
        .unwrap();
    let repo = Arc::new(PostgresWorkflowExecutionRepository::new(pool.clone()));
    let execution = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    repo.save_for_tenant(&tenant, &execution).await.unwrap();
    let bus = Arc::new(EventBus::new(64));
    let intake = ExecutionEventIntake::new(
        Arc::new(TemporalEventListener::new(bus.clone(), repo.clone())),
        repo.clone(),
        Arc::new(PostgresExecutionEventReceipts::new(pool.clone())),
        bus,
    );
    (tenant, execution, repo, intake)
}

/// The end is taken past the events that are missing and names them; they are
/// taken when they come, and the run stays ended (zaru ITEM-2062).
#[tokio::test]
async fn an_end_is_taken_past_missing_events_and_late_ones_leave_it() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (tenant, execution, repo, intake) = a_recorded_run(&db.pool).await;
    let run = execution.id;
    let entered = |sequence| {
        payload(
            run,
            sequence,
            "WorkflowStateEntered",
            serde_json::json!({"state_name": "DEPLOY"}),
        )
    };
    let publish = |event| intake.publish(tenant.as_str(), event);
    let recorded = || async {
        repo.find_by_id_for_tenant(&tenant, run)
            .await
            .unwrap()
            .unwrap()
    };

    assert_eq!(publish(entered(1)).await, Ok(Applied::First));
    assert_eq!(
        publish(entered(4)).await,
        Err(IntakeError::Ahead { sequence: 4 })
    );
    let read_before = recorded().await;
    let end = payload(
        run,
        6,
        "WorkflowExecutionFailed",
        serde_json::json!({"error": "DEPLOY failed"}),
    );
    assert_eq!(publish(end.clone()).await, Ok(Applied::First));
    assert_eq!(publish(end).await, Ok(Applied::Repeated));
    assert!(!repo.save_unfinished(&tenant, &read_before).await.unwrap());
    for late in [4, 2] {
        assert_eq!(publish(entered(late)).await, Ok(Applied::First));
        assert_eq!(publish(entered(late)).await, Ok(Applied::Repeated));
    }

    let ended = recorded().await;
    assert_eq!(ended.status, ExecutionStatus::Failed);
    assert!(ended.running_states.is_empty());
    let listed = repo.find_events_by_execution(run, 100, 0).await.unwrap();
    let sequences: Vec<i64> = listed.iter().map(|event| event.sequence).collect();
    assert_eq!(sequences, vec![1, 2, 4, 6]);
    assert_eq!(
        listed[3].payload["missing_events"],
        serde_json::json!([{"first": 2, "last": 5}])
    );
    db.drop().await;
}

/// The store failed after it had kept the event and before the run's record
/// followed: sent again, the event is applied and stands once.
#[tokio::test]
async fn an_event_half_applied_stands_once_when_it_is_sent_again() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (tenant, execution, repo, intake) = a_recorded_run(&db.pool).await;
    let run = execution.id;
    let entered = payload(
        run,
        1,
        "WorkflowStateEntered",
        serde_json::json!({"state_name": "DEPLOY"}),
    );
    repo.append_event(
        run,
        1,
        entered.event_type.clone(),
        serde_json::to_value(&entered).unwrap(),
        None,
    )
    .await
    .unwrap();

    assert_eq!(
        intake.publish(tenant.as_str(), entered.clone()).await,
        Ok(Applied::First)
    );
    assert_eq!(
        intake.publish(tenant.as_str(), entered).await,
        Ok(Applied::Repeated)
    );

    let listed = repo.find_events_by_execution(run, 100, 0).await.unwrap();
    assert_eq!(listed.len(), 1);
    let recorded = repo.find_by_id_for_tenant(&tenant, run).await.unwrap();
    let running: Vec<String> = recorded
        .unwrap()
        .running_states
        .iter()
        .map(|state| state.as_str().to_string())
        .collect();
    assert_eq!(running, vec!["DEPLOY"]);
    db.drop().await;
}

/// PostgreSQL refuses a NUL character in a text and in a JSON value: an event
/// that brings one is kept with it replaced, and so is the run's record.
#[tokio::test]
async fn an_event_with_a_nul_character_is_kept() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (tenant, execution, repo, intake) = a_recorded_run(&db.pool).await;
    let run = execution.id;
    let events = [
        payload(
            run,
            1,
            "WorkflowStateExited",
            serde_json::json!({"state_name": "DEPLOY", "output": {"stdout": "a\u{0}b"}}),
        ),
        payload(
            run,
            2,
            "WorkflowExecutionFailed",
            serde_json::json!({"error": "no\u{0}", "final_blackboard": {"DEPLOY": "a\u{0}b"}}),
        ),
    ];
    for event in events {
        assert_eq!(
            intake.publish(tenant.as_str(), event).await,
            Ok(Applied::First)
        );
    }
    let listed = repo.find_events_by_execution(run, 100, 0).await.unwrap();
    assert_eq!(listed[0].payload["output"]["stdout"], "a\u{FFFD}b");
    let ended = repo.find_by_id_for_tenant(&tenant, run).await.unwrap();
    let ended = ended.unwrap();
    assert_eq!(ended.status, ExecutionStatus::Failed);
    assert_eq!(
        ended.blackboard.get("DEPLOY"),
        Some(&serde_json::json!("a\u{FFFD}b"))
    );
    db.drop().await;
}

/// A run waiting for its concurrency group, then superseded: both stand in
/// the run's event list, the cancellation with the run that superseded it
/// (ADR-050 Update E4), each once although the worker sent each twice.
#[tokio::test]
async fn a_wait_and_a_superseded_cancellation_stand_once_in_the_runs_event_list() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (tenant, execution, repo, intake) = a_recorded_run(&db.pool).await;

    let holder = "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d";
    let newer = "9d8c7b6a-5f4e-4d3c-8b2a-1f0e9d8c7b6a";
    let events = [
        payload(
            execution.id,
            1,
            "WorkflowConcurrencyWaiting",
            serde_json::json!({"group": "deploy-production", "holder_execution_id": holder}),
        ),
        payload(
            execution.id,
            2,
            "WorkflowExecutionCancelled",
            serde_json::json!({"error": format!("superseded by {newer}")}),
        ),
    ];
    for event in &events {
        assert_eq!(
            intake
                .publish(tenant.as_str(), event.clone())
                .await
                .unwrap(),
            Applied::First
        );
        assert_eq!(
            intake
                .publish(tenant.as_str(), event.clone())
                .await
                .unwrap(),
            Applied::Repeated
        );
    }

    let listed = repo
        .find_events_by_execution(execution.id, 100, 0)
        .await
        .unwrap();
    let kinds: Vec<&str> = listed.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["WorkflowConcurrencyWaiting", "WorkflowExecutionCancelled"]
    );
    let waiting = serde_json::to_string(&listed[0]).unwrap();
    assert!(
        waiting.contains("deploy-production") && waiting.contains(holder),
        "{waiting}"
    );
    let cancelled = serde_json::to_string(&listed[1]).unwrap();
    assert!(
        cancelled.contains(&format!("superseded by {newer}")),
        "{cancelled}"
    );
    db.drop().await;
}
