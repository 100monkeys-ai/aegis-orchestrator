// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a workflow start is charged (AEGIS ADR-072; zaru ITEM-1895), against
//! a real PostgreSQL with the migrations the daemon ships: a run costs one
//! for its tenant and one for its caller, a start that starts nothing costs
//! nothing, and starts made at the same moment cannot pass the limit.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere it says it was skipped and passes.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::ports::{StartWorkflowParams, WorkflowEnginePort};
use aegis_orchestrator_core::application::start_workflow_execution::{
    StandardStartWorkflowExecutionUseCase, StartWorkflowExecutionRequest,
    StartWorkflowExecutionUseCase,
};
use aegis_orchestrator_core::application::stimulus_router::{
    claim, Claim, InMemoryStimulusReceipts, ReceiptKey, StartHold, StimulusReceipts,
};
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::rate_limit::{
    RateLimitBucket, RateLimitError, RateLimitPolicy, RateLimitPolicyResolver,
    RateLimitResourceType, RateLimitScope, RateLimitWindow,
};
use aegis_orchestrator_core::domain::repository::WorkflowRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::rate_limit::{
    CompositeRateLimitEnforcer, GovernorBurstEnforcer, PostgresWindowEnforcer,
};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use async_trait::async_trait;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL")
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
    /// A database of its own on the test server, migrated as the daemon
    /// migrates its own.
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_charge_{}", Uuid::new_v4().simple());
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
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cli/migrations");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .expect("read cli/migrations")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
            .collect();
        files.sort();
        for file in files {
            let sql = std::fs::read_to_string(&file).unwrap();
            sqlx::raw_sql(&sql)
                .execute(&pool)
                .await
                .unwrap_or_else(|e| panic!("apply {}: {e}", file.display()));
        }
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

const WORKFLOW: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: charged
  version: "1.0.0"
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo "start"
      transitions:
        - condition: always
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

const PERSON: &str = "person-1";

/// What the engine does with a start.
#[derive(Clone, Copy)]
enum Engine {
    Starts,
    Refuses,
    NeverAnswers,
}

#[async_trait]
impl WorkflowEnginePort for Engine {
    async fn register_workflow(&self, _: &TemporalWorkflowDefinition) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(&self, _: StartWorkflowParams<'_>) -> anyhow::Result<String> {
        match self {
            Engine::Starts => Ok("run".to_string()),
            Engine::Refuses => anyhow::bail!("connection refused"),
            Engine::NeverAnswers => std::future::pending().await,
        }
    }
}

/// `tenant` starts an hour and a day for the tenant, `person` for a caller.
#[derive(Clone, Copy)]
struct Limits {
    tenant: u64,
    person: u64,
}

impl Limits {
    fn policy(limit: u64) -> RateLimitPolicy {
        RateLimitPolicy {
            resource_type: RateLimitResourceType::WorkflowExecution,
            windows: [RateLimitBucket::Hourly, RateLimitBucket::Daily]
                .into_iter()
                .map(|bucket| {
                    (
                        bucket,
                        RateLimitWindow {
                            limit,
                            window_seconds: bucket.window_seconds(),
                            burst: None,
                        },
                    )
                })
                .collect::<HashMap<_, _>>(),
        }
    }
}

#[async_trait]
impl RateLimitPolicyResolver for Limits {
    async fn resolve_policy(
        &self,
        identity: &UserIdentity,
        _: &TenantId,
        _: &RateLimitResourceType,
    ) -> Result<RateLimitPolicy, RateLimitError> {
        Ok(Self::policy(if identity.sub == PERSON {
            self.person
        } else {
            self.tenant
        }))
    }
}

struct TenantTier;

#[async_trait]
impl aegis_orchestrator_core::application::run_context::TenantRunContexts for TenantTier {
    async fn tenant_context(&self, _: &TenantId) -> Result<String, String> {
        Ok("zaru-pro".to_string())
    }
}

/// A start use case holding the workflow `charged`, and its counters.
struct World {
    start: StandardStartWorkflowExecutionUseCase,
    counters: Arc<PostgresWindowEnforcer>,
}

impl World {
    async fn new(db: &TestDb, engine: Engine, limits: Limits) -> Self {
        let tenant = TenantId::consumer();
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        let workflow = WorkflowParser::parse_yaml(WORKFLOW).expect("the workflow parses");
        workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
        let counters = Arc::new(PostgresWindowEnforcer::new(db.pool.clone()));
        let start = StandardStartWorkflowExecutionUseCase::new(
            workflows,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(engine) as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(16)),
        )
        .with_rate_limiting(
            Arc::new(CompositeRateLimitEnforcer::new(
                Arc::new(GovernorBurstEnforcer::new()),
                counters.clone(),
            )),
            Arc::new(limits),
        );
        start.set_run_contexts(Arc::new(TenantTier));
        Self { start, counters }
    }

    /// Start `workflow` as the person; whether a run started.
    async fn start(&self, workflow: &str) -> bool {
        self.start_under(workflow, None).await
    }

    /// The same, under the key `hold` holds when there is one.
    async fn start_under(&self, workflow: &str, hold: Option<&StartHold>) -> bool {
        let tenant = TenantId::consumer();
        let person = UserIdentity {
            sub: PERSON.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: tenant.clone(),
            },
        };
        let request = StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: workflow.to_string(),
            input: serde_json::json!({}),
            blackboard: None,
            version: None,
            tenant_id: Some(tenant.clone()),
            security_context_name: None,
            intent: None,
        };
        let start = &self.start;
        let started = match hold {
            Some(hold) => {
                start
                    .start_held_for_tenant(&tenant, request, Some(&person), hold)
                    .await
            }
            None => {
                start
                    .start_execution_for_tenant(&tenant, request, Some(&person))
                    .await
            }
        };
        started.is_ok()
    }

    /// What the tenant and the person have been charged, in each window:
    /// `[tenant hourly, tenant daily, person hourly, person daily]`.
    async fn charged(&self) -> [u64; 4] {
        let tenant_id = TenantId::consumer();
        let mut charged = [0; 4];
        for (at, scope) in [
            RateLimitScope::Tenant {
                tenant_id: tenant_id.clone(),
            },
            RateLimitScope::User {
                tenant_id,
                user_id: PERSON.to_string(),
            },
        ]
        .iter()
        .enumerate()
        {
            let open = self
                .counters
                .open_windows(scope, &Limits::policy(1))
                .await
                .unwrap();
            for (offset, bucket) in [RateLimitBucket::Hourly, RateLimitBucket::Daily]
                .iter()
                .enumerate()
            {
                charged[at * 2 + offset] = open.get(bucket).map_or(0, |window| window.count);
            }
        }
        charged
    }
}

const TEN: Limits = Limits {
    tenant: 10,
    person: 10,
};

#[tokio::test]
async fn a_started_run_costs_its_tenant_and_its_caller_one_each() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let world = World::new(&db, Engine::Starts, TEN).await;
    assert!(world.start("charged").await, "the run starts");
    assert_eq!(world.charged().await, [1, 1, 1, 1]);
    db.remove().await;
}

#[tokio::test]
async fn a_start_that_starts_nothing_costs_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let world = World::new(&db, Engine::Refuses, TEN).await;
    assert!(!world.start("no-such-workflow").await);
    assert_eq!(world.charged().await, [0; 4], "the workflow does not exist");
    assert!(!world.start("charged").await);
    assert_eq!(world.charged().await, [0; 4], "the engine refused the run");
    db.remove().await;
}

/// zaru ITEM-1781: a start whose key a later call took over starts nothing
/// and costs nothing; the later call's run is the one that is charged.
#[tokio::test]
async fn a_start_whose_key_was_taken_over_costs_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let world = World::new(&db, Engine::Starts, TEN).await;
    let receipts = Arc::new(InMemoryStimulusReceipts::default());
    let held: Arc<dyn StimulusReceipts> = receipts.clone();
    let key = ReceiptKey {
        tenant_id: TenantId::consumer(),
        source: "carbon-forge".to_string(),
        idempotency_key: "k1".to_string(),
    };
    let Claim::Held(first) = claim(&held, None, key.clone()).await.unwrap() else {
        panic!("a new key is held");
    };
    receipts.lapse(&key).await;
    let Claim::Held(later) = claim(&held, None, key).await.unwrap() else {
        panic!("a lapsed key is taken over");
    };
    assert!(!world.start_under("charged", Some(&first)).await);
    assert_eq!(world.charged().await, [0; 4]);
    assert!(world.start_under("charged", Some(&later)).await);
    assert_eq!(world.charged().await, [1; 4]);
    db.remove().await;
}

#[tokio::test]
async fn a_start_its_callers_own_limit_refuses_costs_the_tenant_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let limits = Limits {
        tenant: 10,
        person: 0,
    };
    let world = World::new(&db, Engine::Starts, limits).await;
    assert!(!world.start("charged").await);
    assert_eq!(world.charged().await, [0; 4]);
    db.remove().await;
}

#[tokio::test]
async fn a_start_dropped_before_its_run_started_costs_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let world = World::new(&db, Engine::NeverAnswers, TEN).await;
    let gone = std::time::Duration::from_secs(2);
    assert!(
        tokio::time::timeout(gone, world.start("charged"))
            .await
            .is_err(),
        "the caller went away while the engine had not answered"
    );
    for _ in 0..50 {
        if world.charged().await == [0; 4] {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(world.charged().await, [0; 4]);
    db.remove().await;
}

#[tokio::test]
async fn starts_at_the_same_moment_cannot_pass_the_limit() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let limits = Limits {
        tenant: 3,
        person: 10,
    };
    let world = World::new(&db, Engine::Starts, limits).await;
    let started = futures::future::join_all((0..10).map(|_| world.start("charged"))).await;
    assert_eq!(started.iter().filter(|started| **started).count(), 3);
    assert_eq!(world.charged().await, [3; 4]);
    db.remove().await;
}
