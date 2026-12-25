// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Harness children (AEGIS ADR-172 D1, migration 112) against a real
//! PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: a child's record is read back as it was written, by its own
//! tenant alone; it ends once, and is then no longer one its node runs; and
//! its storage events are kept under it.

use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::harness::{
    HarnessExecution, HarnessExecutionId, HarnessOutcome, HarnessParent, HarnessProfiles,
    HarnessRepository, HarnessState, HarnessUsage, ReportedTokens, UsageSource,
};
use aegis_orchestrator_core::domain::repository::StorageEventRepository;
use aegis_orchestrator_core::domain::runtime::RunEndpoint;
use aegis_orchestrator_core::domain::shared_kernel::{TenantId, VolumeId};
use aegis_orchestrator_core::infrastructure::repositories::postgres_harness::PostgresHarnessRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_storage_event::PostgresStorageEventRepository;
use chrono::{DateTime, Utc};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_harness_executions_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// A time PostgreSQL holds exactly: whole seconds.
fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_797_000_000 + seconds, 0).unwrap()
}

fn harness(node: &str, started: i64) -> HarnessExecution {
    HarnessExecution {
        id: HarnessExecutionId::new(),
        tenant_id: TenantId::new("t-acme").unwrap(),
        parent: HarnessParent::WorkflowExecution {
            id: Uuid::new_v4(),
            state: "BUILD".to_string(),
        },
        root_person: Some("person-1".to_string()),
        root_run: Some(Uuid::new_v4()),
        security_context_name: "zaru-pro".to_string(),
        profile: HarnessProfiles::built_in()
            .get("claude-code")
            .unwrap()
            .clone(),
        image: "registry.test/node:20".to_string(),
        task: "Fix the failing test".to_string(),
        working_volume_id: VolumeId::new(),
        node_id: node.to_string(),
        endpoint: None,
        state: HarnessState::Running,
        exit_code: None,
        error: None,
        usage: HarnessUsage::default(),
        started_at: at(started),
        ended_at: None,
    }
}

#[tokio::test]
async fn a_harness_child_is_read_back_as_written_and_ends_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresHarnessRepository::new(db.pool.clone());
    let mut first = harness("node-1", 0);
    let second = harness("node-1", 60);
    let elsewhere = harness("node-2", 0);
    for harness in [&second, &first, &elsewhere] {
        repo.insert(harness).await.unwrap();
    }
    let tenant = first.tenant_id.clone();
    assert_eq!(
        repo.find(&tenant, first.id).await.unwrap(),
        Some(first.clone())
    );
    let other = TenantId::new("t-other").unwrap();
    assert_eq!(repo.find(&other, first.id).await.unwrap(), None);

    let endpoint = RunEndpoint {
        network: "aegis-run-test".to_string(),
        address: "10.89.0.3".parse().unwrap(),
        nal_address: "10.89.0.2".parse().unwrap(),
    };
    repo.set_endpoint(first.id, &endpoint).await.unwrap();
    first.endpoint = Some(endpoint);
    assert_eq!(
        repo.running_on("node-1").await.unwrap(),
        vec![first.clone(), second.clone()]
    );

    let outcome = HarnessOutcome {
        ended_at: at(90),
        ..HarnessOutcome::exited(
            0,
            HarnessUsage {
                wall_ms: Some(90_000),
                tokens: Some(ReportedTokens {
                    input: 100,
                    cached_input: 85,
                    output: 7,
                    reported_by: UsageSource::Harness,
                }),
            },
        )
    };
    assert!(repo.end(first.id, &outcome).await.unwrap());
    let late = HarnessOutcome::failed("a second end");
    assert!(!repo.end(first.id, &late).await.unwrap());
    assert!(first.end(&outcome));
    assert_eq!(repo.find(&tenant, first.id).await.unwrap(), Some(first));
    assert_eq!(repo.running_on("node-1").await.unwrap(), vec![second]);
    db.remove().await;
}

#[tokio::test]
async fn a_harness_childs_storage_events_are_kept_under_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let harness = harness("node-1", 0);
    PostgresHarnessRepository::new(db.pool.clone())
        .insert(&harness)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO volumes (id, name, tenant_id, storage_class, backend, size_limit_bytes, \
         status, ownership) VALUES ($1, 'harness', 'aegis-system', '{}', '{}', 1, '{}', '{}')",
    )
    .bind(harness.working_volume_id.0)
    .execute(&db.pool)
    .await
    .unwrap();
    let events = PostgresStorageEventRepository::new(db.pool.clone());
    let event = StorageEvent::UnauthorizedVolumeAccess {
        execution_id: Some(ExecutionId(harness.id.0)),
        workflow_execution_id: None,
        volume_id: harness.working_volume_id,
        attempted_at: at(1),
        caller_node_id: None,
        host_node_id: None,
        transport: None,
    };
    events.save_for_harness(&event).await.unwrap();
    let owner: (Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT harness_execution_id, execution_id FROM storage_events")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(owner, (Some(harness.id.0), None));
    db.remove().await;
}
