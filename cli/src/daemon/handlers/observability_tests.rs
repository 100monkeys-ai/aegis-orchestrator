// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The statuses of the operators' reads: a stimulus that is not there, and
//! storage violations that cannot be read.

use std::sync::Arc;

use axum::middleware::from_fn;
use axum::routing::get;
use axum::Router;
use reqwest::Method;
use serde_json::json;

use super::observability::{get_stimulus_handler, list_storage_violations_handler, OperatorReads};
use super::test_support::{consumer, identity_provider, operator, send, serve};
use crate::daemon::fault_answer::no_inner_words;
use crate::daemon::operator_read_models::OperatorReadModelStore;
use aegis_orchestrator_core::domain::events::{StimulusEvent, StorageEvent};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::repository::{RepositoryError, StorageEventRepository};
use aegis_orchestrator_core::domain::stimulus::StimulusId;
use aegis_orchestrator_core::domain::volume::VolumeId;
use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryStorageEventRepository;

const VIOLATIONS: &str = "/v1/storage/violations";
const INNER: &str = "connection to audit-db-7 refused";

/// A store that cannot be read.
struct Unreadable;

fn unreadable<T>() -> Result<T, RepositoryError> {
    Err(RepositoryError::Database(INNER.to_string()))
}

#[async_trait::async_trait]
impl StorageEventRepository for Unreadable {
    async fn save(&self, _: &StorageEvent) -> Result<(), RepositoryError> {
        unreadable()
    }
    async fn find_by_execution(
        &self,
        _: ExecutionId,
        _: Option<usize>,
    ) -> Result<Vec<StorageEvent>, RepositoryError> {
        unreadable()
    }
    async fn find_by_volume(
        &self,
        _: VolumeId,
        _: Option<usize>,
    ) -> Result<Vec<StorageEvent>, RepositoryError> {
        unreadable()
    }
    async fn find_recent_violations(
        &self,
        _: usize,
        _: usize,
    ) -> Result<Vec<StorageEvent>, RepositoryError> {
        unreadable()
    }
    async fn count_violations(&self) -> Result<u64, RepositoryError> {
        unreadable()
    }
}

/// The two routes over `store`, beneath the layer that stands around every
/// route of the daemon.
async fn served(
    stimuli: Arc<OperatorReadModelStore>,
    store: Arc<dyn StorageEventRepository>,
) -> String {
    let router = Router::new()
        .route("/v1/stimuli/{stimulus_id}", get(get_stimulus_handler))
        .route(VIOLATIONS, get(list_storage_violations_handler))
        .with_state(OperatorReads {
            operator_read_model: stimuli,
            storage_event_repo: store,
        })
        .layer(from_fn(no_inner_words));
    let callers = identity_provider(&[
        ("operator", operator(AegisRole::Readonly), ""),
        ("consumer", consumer("u-1"), ""),
    ]);
    serve(router, Some(callers), None).await
}

#[tokio::test]
async fn an_unknown_stimulus_is_not_found_and_a_known_one_is_answered() {
    let stimuli = OperatorReadModelStore::new();
    let known = StimulusId(uuid::Uuid::new_v4());
    stimuli
        .record_event(DomainEvent::Stimulus(StimulusEvent::StimulusReceived {
            stimulus_id: known,
            source: "github".to_string(),
            received_at: chrono::Utc::now(),
        }))
        .await;
    let base = served(stimuli, Arc::new(InMemoryStorageEventRepository::new())).await;

    let path = format!("/v1/stimuli/{}", uuid::Uuid::new_v4());
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("operator")).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, json!({ "error": "stimulus not found" }));

    let path = format!("/v1/stimuli/{}", known.0);
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("operator")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stimulus"]["source"], "github", "{body}");

    let (status, body) = send(&base, &Method::GET, &path, &None, Some("consumer")).await;
    assert_eq!(status, 403, "{body}");
}

/// An empty list beside the error would read as "nothing was refused".
#[tokio::test]
async fn violations_that_cannot_be_read_are_a_500_without_a_list() {
    let base = served(OperatorReadModelStore::new(), Arc::new(Unreadable)).await;
    let (status, body) = send(&base, &Method::GET, VIOLATIONS, &None, Some("operator")).await;
    assert_eq!(status, 500, "{body}");
    assert!(body.get("items").is_none(), "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(!body.to_string().contains("audit-db-7"), "{body}");
}

#[tokio::test]
async fn a_store_with_no_violations_answers_an_empty_list() {
    let base = served(
        OperatorReadModelStore::new(),
        Arc::new(InMemoryStorageEventRepository::new()),
    )
    .await;
    let (status, body) = send(&base, &Method::GET, VIOLATIONS, &None, Some("operator")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({ "items": [] }));
}
