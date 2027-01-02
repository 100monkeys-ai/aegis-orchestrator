// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Application state container for the daemon HTTP server.

use std::sync::Arc;

use aegis_orchestrator_core::{
    application::{
        canvas_service::CanvasService, credential_service::CredentialManagementService,
        execution::StandardExecutionService, file_operations_service::FileOperationsService,
        lifecycle::StandardAgentLifecycleService,
        register_workflow::StandardRegisterWorkflowUseCase, run_archive_service::RunArchiveService,
        schedule_service::ScheduleService,
        start_workflow_execution::StandardStartWorkflowExecutionUseCase,
        user_volume_service::UserVolumeService, CorrelatedActivityStreamService,
    },
    domain::{
        cluster::NodeClusterRepository,
        iam::{IdentityProvider, RealmRepository},
        node_config::NodeConfigManifest,
        repository::{
            StorageEventRepository, TenantRepository, WorkflowExecutionRepository,
            WorkflowRepository,
        },
    },
    infrastructure::{
        event_bus::EventBus, iam::keycloak_admin_client::KeycloakAdminClient,
        secrets_manager::SecretsManager, temporal_client::TemporalClient,
    },
};
use aegis_orchestrator_swarm::infrastructure::StandardSwarmService;

use super::operator_read_models::OperatorReadModelStore;

#[derive(Clone)]
pub(crate) struct AppState {
    /// The token exchange (AEGIS ADR-164 W3); `None` on a node with no
    /// database or no `spec.workload_identity.api_origin`.
    pub(crate) token_exchange: Option<
        Arc<aegis_orchestrator_core::application::workload_identity_exchange::TokenExchangeService>,
    >,
    /// The machine read (AEGIS ADR-164 W7); `None` where the exchange is.
    pub(crate) machine_read: Option<
        Arc<aegis_orchestrator_core::application::machine_read_service::MachineReadService>,
    >,
    /// A machine token at `/v1/seal/attest` (AEGIS ADR-164 W6); `None`
    /// where the exchange is.
    pub(crate) workload_attestor:
        Option<Arc<aegis_orchestrator_core::application::workload_attest::WorkloadAttestor>>,
    /// The places for large request bodies (`spec.request_bodies`).
    pub(crate) body_places: Arc<crate::daemon::body_places::BodyPlaces>,
    /// `spec.workload_identity.trusted_proxies`.
    pub(crate) trusted_proxies: Arc<Vec<aegis_orchestrator_core::domain::client_address::Cidr>>,
    pub(crate) agent_service: Arc<StandardAgentLifecycleService>,
    pub(crate) execution_service: Arc<StandardExecutionService>,
    pub(crate) execution_repo:
        Arc<dyn aegis_orchestrator_core::domain::repository::ExecutionRepository>,
    pub(crate) correlated_activity_stream_service: Arc<CorrelatedActivityStreamService>,
    pub(crate) cluster_repo: Option<Arc<dyn NodeClusterRepository>>,
    /// The operator's cluster view (ADR-152). `None` without a Postgres pool.
    pub(crate) cluster_overview:
        Option<Arc<aegis_orchestrator_core::infrastructure::cluster::overview::PgClusterOverview>>,
    pub(crate) event_bus: Arc<EventBus>,
    pub(crate) inner_loop_service:
        Arc<aegis_orchestrator_core::application::inner_loop_service::InnerLoopService>,
    /// The daemon's one LLM provider registry: the instance the inner loop
    /// routes every model call through, which `GET /v1/llm/aliases/{alias}`
    /// reads (AEGIS ADR-124 D3). Never a second registry built from the
    /// config: two instances can come apart the day one of them is rebuilt.
    pub(crate) llm_registry: Arc<aegis_orchestrator_core::infrastructure::llm::ProviderRegistry>,
    pub(crate) register_workflow_use_case: Arc<StandardRegisterWorkflowUseCase>,
    pub(crate) start_workflow_execution_use_case: Arc<StandardStartWorkflowExecutionUseCase>,
    pub(crate) workflow_repo: Arc<dyn WorkflowRepository>,
    pub(crate) workflow_execution_repo: Arc<dyn WorkflowExecutionRepository>,
    /// What cancels the agents of a workflow run that is cancelled again.
    pub(crate) run_agents:
        Arc<dyn aegis_orchestrator_core::application::cancelled_run_agents::RunAgentsCanceller>,
    /// Where every global workflow or agent write is recorded:
    /// `admin_audit_log` with a database, in process without one (AEGIS
    /// security-audits/020).
    pub(crate) global_scope_audit:
        Arc<dyn aegis_orchestrator_core::domain::global_scope::GlobalScopeAuditSink>,
    pub(crate) workflow_scope_service:
        Arc<aegis_orchestrator_core::application::workflow_scope::WorkflowScopeService>,
    pub(crate) agent_scope_service:
        Arc<aegis_orchestrator_core::application::agent_scope::AgentScopeService>,
    pub(crate) temporal_client_container: Arc<tokio::sync::RwLock<Option<Arc<TemporalClient>>>>,
    pub(crate) storage_event_repo: Arc<dyn StorageEventRepository>,
    pub(crate) tool_invocation_service:
        Arc<aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService>,
    pub(crate) attestation_service:
        Arc<dyn aegis_orchestrator_core::infrastructure::seal::attestation::AttestationService>,
    /// The key this node signs SEAL security tokens with; `GET /v1/seal/jwks`
    /// publishes it (the JWKS roll).
    pub(crate) seal_issuer:
        Arc<aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer>,
    pub(crate) swarm_service: Arc<StandardSwarmService>,
    pub(crate) operator_read_model: Arc<OperatorReadModelStore>,
    pub(crate) cortex_client:
        Option<Arc<aegis_orchestrator_core::infrastructure::CortexGrpcClient>>,
    /// The per-workflow any_public_host grants (AEGIS ADR-169 D2); `None`
    /// on a node with no database.
    pub(crate) network_grants_store: Option<
        Arc<dyn crate::daemon::handlers::network_grants::AnyPublicHostGrantStore>,
    >,
    /// The plans operators give teams by hand (AEGIS ADR-111, Update
    /// `plan-by-hand-2026-12-23`); `None` on a node with no database.
    pub(crate) team_plan_grants: Option<crate::daemon::handlers::team_plans::TeamPlanGrants>,
    /// The security contexts this node evaluates calls against (AEGIS
    /// DEC-168 C2), for operators to read (ADR-073, clause 13).
    pub(crate) security_contexts:
        Arc<dyn aegis_orchestrator_core::domain::security_context::SecurityContextRepository>,
    /// The audit log's reader (AEGIS ADR-073, clause 13); `None` on a node
    /// with no database.
    pub(crate) audit_log:
        Option<Arc<dyn aegis_orchestrator_core::domain::admin_audit_log::AuditLogReader>>,
    pub(crate) rate_limit_override_repo: Option<
        Arc<aegis_orchestrator_core::infrastructure::rate_limit::RateLimitOverrideRepository>,
    >,
    /// The daemon's rate-limit enforcer (ADR-072), the one the writers
    /// charge; `POST /v1/user/rate-limits/usage` records through it.
    pub(crate) rate_limit_enforcer:
        Option<Arc<dyn aegis_orchestrator_core::domain::rate_limit::RateLimitEnforcer>>,
    pub(crate) api_key_repo: Option<
        Arc<aegis_orchestrator_core::infrastructure::repositories::PostgresApiKeyRepository>,
    >,
    /// MCP clients connected by OAuth (Zaru ADR-0088 O6; migration 075).
    pub(crate) mcp_connections:
        Option<Arc<dyn crate::daemon::handlers::mcp_connections::McpConnectionStore>>,
    pub(crate) iam_service: Option<Arc<dyn IdentityProvider>>,
    /// The operator escalation (AEGIS ADR-129): its routes, the validate
    /// answer, the API-key lookup and the key revocation read it.
    pub(crate) operator_escalations: Option<
        Arc<aegis_orchestrator_core::application::operator_escalation_service::OperatorEscalationService>,
    >,
    pub(crate) tenant_provisioning_service: Option<
        Arc<aegis_orchestrator_core::application::tenant_provisioning::TenantProvisioningService>,
    >,
    /// Identity realm repository for dynamic OIDC realm persistence (ADR-041). Optional until wired.
    #[allow(dead_code)]
    pub(crate) realm_repo: Option<Arc<dyn RealmRepository>>,
    /// BC-11 Credential management service (ADR-078). Optional until DB is available.
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
    /// Secrets manager for `/v1/secrets/*` admin endpoints (ADR-034).
    pub(crate) secrets_manager: Arc<SecretsManager>,
    /// AEGIS ADR-157 D4: the tenants' registered webhook sources; None
    /// without the database.
    pub(crate) webhook_sources: Option<
        Arc<aegis_orchestrator_core::application::webhook_source_service::WebhookSourceService>,
    >,
    /// ADR-021: the stimulus router behind `POST /v1/stimuli`.
    pub(crate) stimulus_router:
        Arc<aegis_orchestrator_core::application::stimulus_router::StimulusRouter>,
    /// AEGIS ADR-157 D4: the webhook deliveries already accepted, so a
    /// replayed delivery starts no run. Remembered for 30 days.
    pub(crate) webhook_deliveries:
        Arc<dyn aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceStore>,
    /// aegis-architecture ITEM-14: the verified HMAC of every delivery
    /// accepted per (tenant, source), so the same signed body again is
    /// refused 409 whatever unsigned headers it carries. Remembered for
    /// `WEBHOOK_REPLAY_WINDOW` (24 hours).
    pub(crate) webhook_digests:
        Arc<dyn aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceStore>,
    pub(crate) user_volume_service: Arc<UserVolumeService>,
    pub(crate) file_operations_service: Arc<FileOperationsService>,
    /// BC-7 Git Repository Binding service (ADR-081). Optional until
    /// the surrounding infrastructure (git2-backed executor, volume
    /// service, OpenBao) is wired in at startup.
    pub(crate) git_repo_service:
        Option<Arc<aegis_orchestrator_core::application::git_repo_service::GitRepoService>>,
    /// BC-7 Vibe-Code Canvas session service (ADR-106 Wave C2). Optional until
    /// the orchestrator is configured with the canvas repository/migration 020.
    pub(crate) canvas_service: Option<Arc<dyn CanvasService>>,
    /// BC-7 Script persistence service (ADR-110 §D7). Optional until a
    /// Postgres pool is available and migration 021 has been applied.
    pub(crate) script_service:
        Option<Arc<aegis_orchestrator_core::application::script_service::ScriptService>>,
    /// Team tenancy service (ADR-111). Optional until a Postgres pool, a
    /// `BillingConfig`, and an `invitation_hmac_key` are all configured.
    #[allow(dead_code)] // handlers land in Phase 2
    pub(crate) team_service:
        Option<Arc<dyn aegis_orchestrator_core::application::team_service::TeamService>>,
    /// Team repository (ADR-111 §Tenant-Context Header Extension). Consumed
    /// by the tenant middleware to resolve `X-Tenant-Id: t-{uuid}` headers
    /// against the team aggregate. Optional until a Postgres pool is
    /// available.
    pub(crate) team_repo: Option<Arc<dyn aegis_orchestrator_core::domain::team::TeamRepository>>,
    /// Membership repository (ADR-111 §Tenant-Context Header Extension).
    /// Consumed by the tenant middleware to gate team-context switching on
    /// Active membership. Optional until a Postgres pool is available.
    pub(crate) membership_repo:
        Option<Arc<dyn aegis_orchestrator_core::domain::team::MembershipRepository>>,
    pub(crate) config: NodeConfigManifest,
    /// The configuration file this node started with, without its secrets,
    /// and the way to the other members' (ADR-073 section 5b).
    pub(crate) local_configs: Arc<aegis_orchestrator_core::application::cluster::LocalConfigs>,
    pub(crate) start_time: std::time::Instant,
    /// Whether the database answers, as `/health/ready` reports it.
    pub(crate) database_readiness: Arc<crate::daemon::handlers::health::DatabaseReadiness>,
    /// The built-in workflows the Temporal worker has not taken yet, as
    /// `/health/ready` names them.
    pub(crate) builtin_workflows: Arc<crate::daemon::builtin_workflows::BuiltinWorkflows>,
    /// This node's own executable, served as an edge daemon release
    /// (ADR-157 D10, Update of 2026-12-10).
    pub(crate) daemon_release: Arc<crate::daemon::handlers::daemon_release::SelfRelease>,
    /// Keycloak Admin REST client for colony management endpoints.
    pub(crate) keycloak_admin: Option<Arc<KeycloakAdminClient>>,
    /// Tenant repository for subscription queries.
    pub(crate) tenant_repo: Option<Arc<dyn TenantRepository>>,
    /// Billing repository for Stripe subscription state persistence.
    pub(crate) billing_repo:
        Option<Arc<dyn aegis_orchestrator_core::infrastructure::repositories::BillingRepository>>,
    /// Stripe billing configuration from `NodeConfigSpec.billing`.
    pub(crate) billing_config: Option<aegis_orchestrator_core::domain::node_config::BillingConfig>,
    /// The prices shown to everybody, read from Stripe now and then.
    pub(crate) price_list: Arc<crate::daemon::handlers::price_list::PriceList>,
    /// The ends of teams' plans (AEGIS ADR-111, Update
    /// `a-plan-ends-2026-12-23`); `None` on a node with no database.
    pub(crate) team_plan_ends: Option<crate::daemon::handlers::team_plan_ends::TeamPlanEnds>,
    /// Effective personal-tier synchronizer (ADR-111 Phase 3). Owns all writes
    /// to the Keycloak `zaru_tier` attribute, computing `max(personal,
    /// active_colony_tiers)` before each write. Optional until Keycloak admin,
    /// billing repo, team repo, and membership repo are all wired.
    pub(crate) effective_tier_service: Option<
        Arc<dyn aegis_orchestrator_core::application::effective_tier_service::EffectiveTierService>,
    >,
    /// The one source of a person's tier (AEGIS ADR-081, Update of
    /// 2026-12-12): API keys, the attest route, the REST identity, webhook
    /// sources' owners read it. Absent on a node with no database.
    pub(crate) person_tiers: Option<
        Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers>,
    >,
    /// The request path's person tier: [`Self::person_tiers`] remembered
    /// briefly per person (`request_context_cache`). Read only by the
    /// middleware that holds a request's identity to its person's tier.
    pub(crate) request_tiers: Option<
        Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers>,
    >,
    /// The tenant middleware's team lookups, remembered briefly.
    pub(crate) team_access:
        Arc<aegis_orchestrator_core::application::request_context_cache::TeamAccessCache>,
    /// Base URL for the zaru-client service (e.g. `https://myzaru.com`).
    /// Loaded from the `ZARU_URL` environment variable. Used to call internal
    /// endpoints such as `/api/internal/invalidate-sessions` after a tier change.
    pub(crate) zaru_url: Option<String>,
    /// Shared secret for zaru-client internal endpoints.
    /// Loaded from the `ZARU_INTERNAL_SECRET` environment variable.
    pub(crate) zaru_internal_secret: Option<String>,
    /// ADR-117: bundle for the `/v1/edge/*` REST surface and edge-side
    /// dispatcher hooks. `None` on deployments where a Postgres pool is not
    /// available or the controller is configured without edge enrollment.
    pub(crate) edge_api: Option<aegis_orchestrator_core::api::rest::edge::EdgeApiState>,
    /// A person's schedules and their fires (AEGIS ADR-139); `None` on a
    /// node without one, where every schedule route answers 503.
    pub(crate) schedule_service: Option<Arc<ScheduleService>>,
    /// The archive of runs that ended; `None` on a node with no database,
    /// where its routes answer 503.
    pub(crate) run_archive: Option<Arc<RunArchiveService>>,
    /// A person's profiles (AEGIS ADR-140); `None` on a node without a
    /// credential service, where every profile route answers 503.
    pub(crate) profile_service: Option<
        Arc<aegis_orchestrator_core::application::profile_service::ProfileService>,
    >,
    /// Reads a run's steps and their output (zaru ITEM-2054).
    pub(crate) run_steps: Arc<aegis_orchestrator_core::application::run_steps::RunStepsReader>,
    /// A run's artifacts (AEGIS ADR-050, Update of 2026-12-21, E8); `None`
    /// on a node that keeps none, where every artifact route answers 503.
    pub(crate) step_files:
        Option<Arc<aegis_orchestrator_core::application::step_files::StepFilesUseCase>>,
    /// The daemon's core Postgres pool, the one its repositories use; `None`
    /// on a node with no database. A handler that queries directly uses it
    /// and never opens a pool of its own (zaru ITEM-1461).
    pub(crate) db_pool: Option<sqlx::PgPool>,
}

impl AppState {
    /// What the ADR-111 team switch reads: the team and membership
    /// repositories and the event bus its audit event is published on. The
    /// tenant middleware is built with it, and so are the SEAL routes it
    /// does not cover (`/v1/seal/attest`, `/v1/seal/tools`), so every route
    /// honours `X-Tenant-Id` by the same decision.
    pub(crate) fn tenant_middleware_state(
        &self,
    ) -> aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState {
        aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState {
            team_repo: self.team_repo.clone(),
            membership_repo: self.membership_repo.clone(),
            event_bus: self.event_bus.clone(),
            team_access: self.team_access.clone(),
            tenant_repo: self.tenant_repo.clone(),
        }
    }
}

#[cfg(test)]
mod remembered_tier_tests {
    use std::path::Path;

    /// ADR-081, Update of 2026-12-13: only the REST request's identity reads a
    /// person's tier from what is remembered. Quotas, API keys, attestation
    /// and billing hold the source itself and read it each time, so no file of
    /// the daemon but the three that build, hold and mount it names it.
    #[test]
    fn only_the_request_identity_reads_the_remembered_tier() {
        let daemon = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/daemon");
        let wiring = ["server.rs", "router.rs", "state.rs"].map(|name| daemon.join(name));
        let mut read = 0;
        let mut dirs = vec![daemon];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("the daemon's sources are readable") {
                let path = entry.expect("a directory entry").path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if wiring.contains(&path) || path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).expect("a source file is readable");
                read += 1;
                for remembered in ["request_tiers", "tier_cache", "CachedPersonTiers"] {
                    let named = source.contains(remembered);
                    assert!(!named, "{} names {remembered}", path.display());
                }
            }
        }
        assert!(read > 10, "only {read} daemon sources were read");
    }
}
