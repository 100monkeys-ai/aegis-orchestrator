// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-072 §4 step 3 against a real PostgreSQL, with the migrations
//! the daemon ships (`cli/migrations`, applied in order): a consumer's tier
//! is the one the store the `zaru_tier` claim is written from holds
//! (`EffectiveTierService::compute_effective_tier`), not the tier a writer
//! guessed when it rebuilt the identity (AEGIS known defect
//! `pro-tenant-refused-on-free-limits-2026-10-10`).
//!
//! Each writer here is built as the daemon builds it: the policy resolver
//! from the pool (`server.rs`), the composite enforcer over the burst and
//! window enforcers. The rebuilt identities are the writers' own: the
//! dispatch gateway's consumer at Free (`dispatch.rs`), and a schedule's
//! owner from its stored `owner_zaru_tier` (`ScheduleOwner::to_identity`).
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere it says it was skipped and passes.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use aegis_orchestrator_core::application::agent::AgentLifecycleService;
use aegis_orchestrator_core::application::execution::ExecutionService;
use aegis_orchestrator_core::application::ports::{
    ScheduleEnginePort, StartWorkflowParams, TemporalScheduleDescription, TemporalScheduleSpec,
    WorkflowEnginePort,
};
use aegis_orchestrator_core::application::schedule_service::{ScheduleService, ServiceRunStarter};
use aegis_orchestrator_core::application::start_workflow_execution::StandardStartWorkflowExecutionUseCase;
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition;
use aegis_orchestrator_core::domain::agent::{Agent, AgentId, AgentManifest, AgentScope};
use aegis_orchestrator_core::domain::events::ExecutionEvent;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, Iteration,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::rate_limit::{
    tier_defaults, RateLimitBucket, RateLimitEnforcer, RateLimitPolicy, RateLimitPolicyResolver,
    RateLimitResourceType, RateLimitScope,
};
use aegis_orchestrator_core::domain::repository::{AgentVersion, WorkflowRepository};
use aegis_orchestrator_core::domain::schedule::{
    FireOutcome, RecurrenceInput, Schedule, ScheduleDraft, ScheduleRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, Workflow, WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::rate_limit::{
    CompositeRateLimitEnforcer, GovernorBurstEnforcer, HierarchicalPolicyResolver,
    PostgresWindowEnforcer,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_schedule::InMemoryScheduleRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{Duration, Utc};
use futures::Stream;
use serde_json::json;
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
        let name = format!("aegis_tier_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(8)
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

/// A consumer subscriber: a Keycloak `sub` and the personal tenant
/// `u-<hex>` it maps to.
fn subscriber() -> (String, TenantId) {
    let sub = Uuid::new_v4().to_string();
    let tenant = TenantId::for_consumer_user(&sub).unwrap();
    (sub, tenant)
}

/// The personal tenant and its active subscription at `tier`, as billing
/// stores them: the rows `compute_effective_tier` reads.
async fn subscribed(pool: &PgPool, sub: &str, tenant: &TenantId, tier: &str) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1)",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .expect("store the personal tenant");
    sqlx::query(
        "INSERT INTO tenant_subscriptions (tenant_id, stripe_customer_id, tier, status, user_sub) \
         VALUES ($1, 'cus_test', $2, 'active', $3)",
    )
    .bind(tenant.as_str())
    .bind(tier)
    .bind(sub)
    .execute(pool)
    .await
    .expect("store the subscription");
}

/// `count` charges of `resource` made an hour ago for `scope`, stored in a
/// daily window opened an hour ago.
async fn charged_today(pool: &PgPool, scope: &RateLimitScope, resource: &str, count: i64) {
    let (scope_type, scope_id) = PostgresWindowEnforcer::scope_parts(scope);
    sqlx::query(
        "INSERT INTO rate_limit_counters \
         (scope_type, scope_id, resource_type, bucket, window_start, counter) \
         VALUES ($1, $2, $3, 'daily', $4, $5)",
    )
    .bind(scope_type)
    .bind(&scope_id)
    .bind(resource)
    .bind(Utc::now() - Duration::hours(1))
    .bind(count)
    .execute(pool)
    .await
    .expect("store the day's charges");
}

/// The daemon's enforcer: burst first, then the stored windows.
fn enforcer(pool: &PgPool) -> Arc<dyn RateLimitEnforcer> {
    Arc::new(CompositeRateLimitEnforcer::new(
        Arc::new(GovernorBurstEnforcer::new()),
        Arc::new(PostgresWindowEnforcer::new(pool.clone())),
    ))
}

/// The daemon's resolver (`server.rs`).
fn resolver(pool: &PgPool) -> Arc<dyn RateLimitPolicyResolver> {
    Arc::new(HierarchicalPolicyResolver::new(pool.clone()))
}

/// A consumer identity carrying the claim `zaru_tier`.
fn consumer(sub: &str, tenant: &TenantId, zaru_tier: ZaruTier) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier,
            tenant_id: tenant.clone(),
        },
    }
}

/// (a) A model call through the dispatch gateway, whose identity is the
/// execution's initiating user rebuilt at Free (`dispatch.rs`), for a Pro
/// subscriber who has made 600 model calls today: Pro's daily 3,000 bound
/// it, not Free's 500.
#[tokio::test]
async fn a_pro_subscribers_dispatched_model_call_after_600_today_is_allowed() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (sub, tenant) = subscriber();
    subscribed(&db.pool, &sub, &tenant, "pro").await;
    let scope = RateLimitScope::User {
        tenant_id: tenant.clone(),
        user_id: sub.clone(),
    };
    charged_today(&db.pool, &scope, "llm_call", 600).await;

    // The dispatch gateway's identity, as `dispatch.rs` builds it.
    let identity = consumer(&sub, &tenant, ZaruTier::Free);
    let policy = resolver(&db.pool)
        .resolve_policy(&identity, &tenant, &RateLimitResourceType::LlmCall)
        .await
        .expect("resolve the policy");
    let decision = enforcer(&db.pool)
        .check_and_increment(&scope, &policy, 1)
        .await
        .expect("check the charge");
    db.remove().await;

    // The inner loop's refusal sentence (`inner_loop_service.rs`), from the
    // decision it would refuse on.
    let retry_hint = decision
        .retry_after_seconds
        .map(|s| format!(", retry after {s}s"))
        .unwrap_or_default();
    assert!(
        decision.allowed,
        "Rate limit exceeded for LLM calls{retry_hint}"
    );
}

/// The limit of a person's model calls in a day, as the resolver answers it.
async fn daily_model_calls(pool: &PgPool, identity: &UserIdentity, tenant: &TenantId) -> u64 {
    resolver(pool)
        .resolve_policy(identity, tenant, &RateLimitResourceType::LlmCall)
        .await
        .expect("resolve the policy")
        .windows[&RateLimitBucket::Daily]
        .limit
}

/// ADR-072 §4: the user's override, else the tenant's, else the tier's
/// default, each read as the one above it is removed.
#[tokio::test]
async fn a_users_override_beats_the_tenants_which_beats_the_tiers_default() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (sub, tenant) = subscriber();
    subscribed(&db.pool, &sub, &tenant, "pro").await;
    let identity = consumer(&sub, &tenant, ZaruTier::Pro);
    sqlx::query(
        "INSERT INTO rate_limit_overrides (tenant_id, user_id, resource_type, bucket, limit_value) \
         VALUES ($1, NULL, 'llm_call', 'daily', 20), (NULL, $2, 'llm_call', 'daily', 7)",
    )
    .bind(tenant.as_str())
    .bind(&sub)
    .execute(&db.pool)
    .await
    .expect("store both overrides");

    let with_both = daily_model_calls(&db.pool, &identity, &tenant).await;
    sqlx::query("DELETE FROM rate_limit_overrides WHERE user_id = $1")
        .bind(&sub)
        .execute(&db.pool)
        .await
        .expect("remove the user's override");
    let with_the_tenants = daily_model_calls(&db.pool, &identity, &tenant).await;
    sqlx::query("DELETE FROM rate_limit_overrides WHERE tenant_id = $1")
        .bind(tenant.as_str())
        .execute(&db.pool)
        .await
        .expect("remove the tenant's override");
    let with_none = daily_model_calls(&db.pool, &identity, &tenant).await;
    db.remove().await;

    let default = tier_defaults(&ZaruTier::Pro)
        .into_iter()
        .find(|policy| policy.resource_type == RateLimitResourceType::LlmCall)
        .expect("Pro has a default for model calls")
        .windows[&RateLimitBucket::Daily]
        .limit;
    assert_eq!((with_both, with_the_tenants, with_none), (7, 20, default));
}

/// Every schedule start of this test is refused only by a call it makes.
struct NoAgents;

#[async_trait]
impl ExecutionService for NoAgents {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        _: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<aegis_orchestrator_core::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!("not exercised")
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: aegis_orchestrator_core::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<aegis_orchestrator_core::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
}

#[async_trait]
impl AgentLifecycleService for NoAgents {
    async fn list_agent_versions_by_name(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
        _: &str,
    ) -> anyhow::Result<Vec<aegis_orchestrator_core::domain::agent::Agent>> {
        Ok(Vec::new())
    }

    async fn change_agent_status(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
        _: &str,
        _: Option<&str>,
        _: aegis_orchestrator_core::domain::agent::AgentStatus,
    ) -> anyhow::Result<
        aegis_orchestrator_core::domain::repository::StatusChange<
            aegis_orchestrator_core::domain::agent::Agent,
        >,
    > {
        Ok(aegis_orchestrator_core::domain::repository::StatusChange::NotFound)
    }

    async fn deploy_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentManifest,
        _: bool,
        _: AgentScope,
        _: Option<&UserIdentity>,
    ) -> Result<AgentId> {
        anyhow::bail!("not exercised")
    }
    async fn get_agent_for_tenant(&self, _: &TenantId, _: AgentId) -> Result<Agent> {
        anyhow::bail!("not exercised")
    }
    async fn update_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
        _: AgentManifest,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn list_agents_for_tenant(&self, _: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }
    async fn lookup_agent_for_tenant(&self, _: &TenantId, _: &str) -> Result<Option<AgentId>> {
        Ok(None)
    }
    async fn lookup_agent_visible_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
    }
    async fn lookup_agent_for_tenant_with_version(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
    }
    async fn list_agents_visible_for_tenant(&self, _: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }
    async fn list_versions_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

/// Temporal's schedule service, answering every call.
struct QuietTemporal;

#[async_trait]
impl ScheduleEnginePort for QuietTemporal {
    async fn create_schedule(&self, _: &TemporalScheduleSpec) -> Result<()> {
        Ok(())
    }
    async fn update_schedule(&self, _: &TemporalScheduleSpec) -> Result<()> {
        Ok(())
    }
    async fn set_schedule_paused(&self, _: &str, _: bool) -> Result<()> {
        Ok(())
    }
    async fn delete_schedule(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn describe_schedule(&self, _: &str) -> Result<Option<TemporalScheduleDescription>> {
        Ok(None)
    }
}

/// Temporal's workflow service, starting every workflow.
struct StartingTemporal;

#[async_trait]
impl WorkflowEnginePort for StartingTemporal {
    async fn register_workflow(&self, _: &TemporalWorkflowDefinition) -> Result<()> {
        Ok(())
    }
    async fn start_workflow(&self, _: StartWorkflowParams<'_>) -> Result<String> {
        Ok("run".to_string())
    }
}

/// A one-state workflow with no input schema.
fn one_state_workflow(name: &str) -> Workflow {
    let mut states = HashMap::new();
    states.insert(
        StateName::new("DONE").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo done".to_string(),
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
    Workflow::new(
        WorkflowMetadata {
            name: name.to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("DONE").unwrap(),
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

/// (b) A schedule's fire, whose owner is rebuilt from the stored
/// `owner_zaru_tier` `free` (written when the claim read Free), for a Pro
/// subscriber who has started 11 workflows today: the run starts, bound by
/// Pro's daily 100, not Free's 10.
#[tokio::test]
async fn a_pro_subscribers_schedule_stored_at_free_starts_after_11_today() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (sub, tenant) = subscriber();
    subscribed(&db.pool, &sub, &tenant, "pro").await;
    charged_today(
        &db.pool,
        &RateLimitScope::User {
            tenant_id: tenant.clone(),
            user_id: sub.clone(),
        },
        "workflow_execution",
        11,
    )
    .await;

    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows
        .save_for_tenant(&tenant, &one_state_workflow("email-inbox-triage"))
        .await
        .unwrap();
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let start = StandardStartWorkflowExecutionUseCase::new(
        workflows,
        executions.clone(),
        Arc::new(tokio::sync::RwLock::new(Some(
            Arc::new(StartingTemporal) as Arc<dyn WorkflowEnginePort>
        ))),
        Arc::new(EventBus::new(8)),
    )
    .with_rate_limiting(enforcer(&db.pool), resolver(&db.pool));
    start.set_run_contexts(Arc::new(TenantTier));
    let runs = ServiceRunStarter::new(
        Arc::new(NoAgents),
        Arc::new(NoAgents),
        Some(Arc::new(start)),
        Some(executions),
    );
    let store = Arc::new(InMemoryScheduleRepository::new());
    let service = ScheduleService::new(store.clone(), Arc::new(QuietTemporal), Arc::new(runs));

    // The schedule as it was made while the owner's claim read Free.
    let schedule = Schedule::create(
        ScheduleDraft {
            name: Some("triage".into()),
            target_kind: Some("workflow".into()),
            target: Some("email-inbox-triage".into()),
            intent: Some("triage my inbox".into()),
            input: Some(json!({})),
            recurrence: Some(RecurrenceInput {
                cron: Some("30 8 * * *".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        &consumer(&sub, &tenant, ZaruTier::Free),
        tenant.clone(),
        Utc::now(),
    )
    .unwrap();
    store.insert(&schedule).await.unwrap();

    let fire = service
        .fire(&tenant, schedule.id, Utc::now())
        .await
        .expect("the fire is decided");
    db.remove().await;

    assert_eq!(
        fire.outcome,
        FireOutcome::Started,
        "{}",
        fire.detail.unwrap_or_default()
    );
}

/// (c) A consumer the store holds nothing for (no subscription, no
/// membership) keeps the tier its own claim carries.
#[tokio::test]
async fn a_consumer_with_no_stored_tier_keeps_the_identitys_claim() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (sub, tenant) = subscriber();
    let resolver = resolver(&db.pool);
    let mut resolved = Vec::new();
    for claim in [ZaruTier::Free, ZaruTier::Pro] {
        let policy = resolver
            .resolve_policy(
                &consumer(&sub, &tenant, claim.clone()),
                &tenant,
                &RateLimitResourceType::WorkflowExecution,
            )
            .await
            .expect("resolve the policy");
        resolved.push((claim, policy));
    }
    db.remove().await;

    for (claim, policy) in resolved {
        let expected = tier_defaults(&claim)
            .into_iter()
            .find(|p| p.resource_type == RateLimitResourceType::WorkflowExecution)
            .unwrap();
        assert_eq!(policy, expected, "the claim {claim:?} was not kept");
    }
}

/// Every tenant's own tier context, for a run no person started (AEGIS
/// ADR-169 D2), as these tests read it.
struct TenantTier;

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::run_context::TenantRunContexts for TenantTier {
    async fn tenant_context(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
    ) -> Result<String, String> {
        Ok("zaru-pro".to_string())
    }
}

/// The identity the tenant-scope checks resolve with:
/// `ExecutionService::start_execution` (`execution.rs`) and
/// `StartWorkflowExecutionUseCase::start_execution_for_tenant`
/// (`start_workflow_execution.rs`) build it for the tenant they charge.
fn tenant_scope(tenant: &TenantId) -> UserIdentity {
    UserIdentity {
        sub: "tenant-scope".to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::TenantUser {
            tenant_slug: tenant.as_str().to_string(),
        },
    }
}

/// The Temporal worker, which starts a workflow's agent states over gRPC
/// `ExecuteAgent` with the run's tenant as `x-tenant-id` (AEGIS ADR-100
/// D4, D5).
fn temporal_worker() -> UserIdentity {
    UserIdentity {
        sub: "service-account-aegis-temporal-worker".to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ServiceAccount {
            client_id: "aegis-temporal-worker".to_string(),
        },
    }
}

/// `tier`'s default policy for `resource` (ADR-072 §3).
fn default_of(tier: &ZaruTier, resource: &RateLimitResourceType) -> RateLimitPolicy {
    tier_defaults(tier)
        .into_iter()
        .find(|p| &p.resource_type == resource)
        .unwrap()
}

/// (d) A Free person's own tenant (no subscription, no team): its
/// tenant-scope agent and workflow execution limits are Free's (100 agent
/// executions a month, 20 a day), for a direct start and for a workflow
/// agent state the Temporal worker starts alike, not Enterprise's 200,000
/// (aegis-architecture W95, review r2 batch 08 at r9186). With 20 agent
/// executions charged today, the 21st is refused.
#[tokio::test]
async fn a_free_tenants_executions_are_held_to_free_limits_at_tenant_scope() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (_sub, tenant) = subscriber();
    let resolver = resolver(&db.pool);
    let mut resolved = Vec::new();
    for (who, identity) in [
        ("the tenant scope", tenant_scope(&tenant)),
        ("the Temporal worker", temporal_worker()),
    ] {
        for resource in [
            RateLimitResourceType::AgentExecution,
            RateLimitResourceType::WorkflowExecution,
        ] {
            let policy = resolver
                .resolve_policy(&identity, &tenant, &resource)
                .await
                .expect("resolve the policy");
            resolved.push((who, resource, policy));
        }
    }
    let scope = RateLimitScope::Tenant {
        tenant_id: tenant.clone(),
    };
    charged_today(&db.pool, &scope, "agent_execution", 20).await;
    let policy = resolver
        .resolve_policy(
            &tenant_scope(&tenant),
            &tenant,
            &RateLimitResourceType::AgentExecution,
        )
        .await
        .expect("resolve the policy");
    let decision = enforcer(&db.pool)
        .check_and_increment(&scope, &policy, 1)
        .await
        .expect("check the charge");
    db.remove().await;

    for (who, resource, policy) in resolved {
        assert_eq!(
            policy,
            default_of(&ZaruTier::Free, &resource),
            "{who}'s {resource:?} limit in a Free tenant is not Free's"
        );
    }
    assert!(
        !decision.allowed,
        "a Free tenant's 21st agent execution today was allowed"
    );
}

/// A team as `TeamService::provision_team` stores it, owned by `owner`: its
/// tenant, its row at Business, and its own subscription row, whose status
/// is `none` until Stripe sells the team a plan of its own.
async fn team_of(pool: &PgPool, owner: &str, own: (&str, &str), status: &str) -> TenantId {
    let id = Uuid::new_v4();
    let tenant = TenantId::from_string(&format!("t-{id}")).unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1)",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .expect("store the team's tenant");
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id, status) \
         VALUES ($1, $2, 'team', $3, 'business', $2, $4)",
    )
    .bind(id)
    .bind(tenant.as_str())
    .bind(owner)
    .bind(status)
    .execute(pool)
    .await
    .expect("store the team");
    sqlx::query(
        "INSERT INTO tenant_subscriptions (tenant_id, stripe_customer_id, tier, status) \
         VALUES ($1, $1, $2, $3)",
    )
    .bind(tenant.as_str())
    .bind(own.0)
    .bind(own.1)
    .execute(pool)
    .await
    .expect("store the team's own subscription");
    tenant
}

/// A person with a subscription of their own at `tier`, in `status`.
async fn subscriber_in(pool: &PgPool, tier: &str, status: &str) -> String {
    let (sub, tenant) = subscriber();
    subscribed(pool, &sub, &tenant, tier).await;
    sqlx::query("UPDATE tenant_subscriptions SET status = $2 WHERE tenant_id = $1")
        .bind(tenant.as_str())
        .bind(status)
        .execute(pool)
        .await
        .expect("set the subscription's status");
    sub
}

/// The tier a team's executions are held to, for the tenant scope and for
/// the Temporal worker's agent states alike.
async fn held_to(pool: &PgPool, team: &TenantId) -> ZaruTier {
    let resolver = resolver(pool);
    let resource = RateLimitResourceType::WorkflowExecution;
    let mut policies = Vec::new();
    for identity in [tenant_scope(team), temporal_worker()] {
        policies.push(
            resolver
                .resolve_policy(&identity, team, &resource)
                .await
                .expect("resolve the policy"),
        );
    }
    assert_eq!(policies[0], policies[1]);
    [
        ZaruTier::Free,
        ZaruTier::Pro,
        ZaruTier::Business,
        ZaruTier::Enterprise,
    ]
    .into_iter()
    .find(|tier| default_of(tier, &resource) == policies[0])
    .expect("a tier's own defaults")
}

/// (f) A team's tenant is held to its owner's own active Business or
/// Enterprise subscription (AEGIS ADR-111; aegis-architecture Q-3), or to
/// the team's own active subscription where that is higher. An owner's
/// lapsed, unpaid or Pro subscription gives a team nothing, and neither does
/// a suspended team's owner.
#[tokio::test]
async fn a_teams_tenant_is_held_to_its_owners_own_subscription() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    // The owner's subscription, the team's own, the team's status, its tier.
    let none = ("business", "none");
    let cases = [
        (("business", "active"), none, "active", ZaruTier::Business),
        (
            ("enterprise", "active"),
            none,
            "active",
            ZaruTier::Enterprise,
        ),
        (("business", "trialing"), none, "active", ZaruTier::Business),
        (("pro", "active"), none, "active", ZaruTier::Free),
        (("business", "past_due"), none, "active", ZaruTier::Free),
        (("business", "canceled"), none, "active", ZaruTier::Free),
        (("business", "active"), none, "suspended", ZaruTier::Free),
        (
            ("business", "active"),
            ("enterprise", "active"),
            "active",
            ZaruTier::Enterprise,
        ),
        (
            ("business", "active"),
            ("pro", "active"),
            "active",
            ZaruTier::Business,
        ),
        (
            ("business", "canceled"),
            ("business", "active"),
            "active",
            ZaruTier::Business,
        ),
    ];
    let mut held = Vec::new();
    for (owners, own, status, _) in &cases {
        let owner = subscriber_in(&db.pool, owners.0, owners.1).await;
        let team = team_of(&db.pool, &owner, *own, status).await;
        held.push(held_to(&db.pool, &team).await);
    }
    db.remove().await;

    for ((owners, own, status, expected), held) in cases.iter().zip(&held) {
        assert_eq!(
            held, expected,
            "owner {owners:?}, the team's own {own:?}, team {status}"
        );
    }
}

/// (g) What an owner has through another team is not theirs to give: only
/// their own subscription counts, never their effective tier.
#[tokio::test]
async fn an_owners_membership_of_another_team_gives_their_own_team_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let payer = subscriber_in(&db.pool, "enterprise", "active").await;
    let payers_team = team_of(&db.pool, &payer, ("business", "none"), "active").await;
    let (member, _) = subscriber();
    sqlx::query(
        "INSERT INTO team_memberships (team_id, user_id, role, status) \
         SELECT id, $1, 'member', 'active' FROM teams WHERE tenant_id = $2",
    )
    .bind(&member)
    .bind(payers_team.as_str())
    .execute(&db.pool)
    .await
    .expect("store the membership");
    let members_team = team_of(&db.pool, &member, ("business", "none"), "active").await;

    let payers = held_to(&db.pool, &payers_team).await;
    let members = held_to(&db.pool, &members_team).await;
    db.remove().await;
    assert_eq!(payers, ZaruTier::Enterprise);
    assert_eq!(members, ZaruTier::Free);
}

/// (h) A team whose owner cannot be read has no tier: the resolution fails,
/// and never answers Free or any other tier as a guess.
#[tokio::test]
async fn a_team_whose_owner_cannot_be_read_has_no_guessed_tier() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let owner = subscriber_in(&db.pool, "business", "active").await;
    let team = team_of(&db.pool, &owner, ("business", "none"), "active").await;
    sqlx::query("ALTER TABLE teams RENAME TO teams_away")
        .execute(&db.pool)
        .await
        .expect("make the teams unreadable");
    let resolved = resolver(&db.pool)
        .resolve_policy(
            &tenant_scope(&team),
            &team,
            &RateLimitResourceType::WorkflowExecution,
        )
        .await;
    db.remove().await;
    assert!(resolved.is_err(), "{resolved:?}");
}

/// (e) An Enterprise subscriber's own tenant, and the platform's own
/// tenants, keep Enterprise's limits at tenant scope.
#[tokio::test]
async fn enterprise_and_platform_tenants_keep_enterprise_limits_at_tenant_scope() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (sub, tenant) = subscriber();
    subscribed(&db.pool, &sub, &tenant, "enterprise").await;
    let resolver = resolver(&db.pool);
    let mut resolved = Vec::new();
    for tenant in [tenant, TenantId::system(), TenantId::consumer()] {
        for identity in [tenant_scope(&tenant), temporal_worker()] {
            let policy = resolver
                .resolve_policy(&identity, &tenant, &RateLimitResourceType::AgentExecution)
                .await
                .expect("resolve the policy");
            resolved.push((tenant.clone(), identity.sub, policy));
        }
    }
    db.remove().await;

    for (tenant, who, policy) in resolved {
        assert_eq!(
            policy,
            default_of(
                &ZaruTier::Enterprise,
                &RateLimitResourceType::AgentExecution
            ),
            "{who} in {} lost Enterprise's limit",
            tenant.as_str()
        );
    }
}
