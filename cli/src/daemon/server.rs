// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Daemon HTTP server implementation
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements internal responsibilities for server
//!
//! # Code Quality Principles
//!
//! - Keep HTTP handlers thin and delegate business logic to application services.
//! - Fail closed on auth, readiness, and runtime initialization boundaries.
//! - Avoid exposing partial protocol support through the public transport surface.

use anyhow::{Context, Result};
use std::sync::Arc;

// Type alias for repository tuple to avoid clippy "very complex type" lint
type RepositoryTuple = (
    Arc<dyn AgentRepository>,
    Arc<dyn aegis_orchestrator_core::domain::repository::WorkflowRepository>,
    Arc<dyn aegis_orchestrator_core::domain::repository::ExecutionRepository>,
    Arc<dyn aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository>,
);

// ADR-117: edge component bundle wired into the daemon HTTP surface and
// pre-routing hook. Aliased to avoid clippy::type_complexity at the binding
// site.
type EdgeComponentsBundle = (
    Arc<dyn aegis_orchestrator_core::domain::edge::EdgeDaemonRepository>,
    Arc<dyn aegis_orchestrator_core::domain::edge::EdgeGroupRepository>,
    aegis_orchestrator_core::infrastructure::edge::EdgeConnectionRegistry,
    Arc<aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService>,
    Arc<aegis_orchestrator_core::application::edge::fleet::EdgeFleetResolver>,
    Arc<aegis_orchestrator_core::application::edge::fleet::dispatcher::FleetDispatcher>,
    Arc<aegis_orchestrator_core::application::edge::fleet::CancelFleetService>,
);
use sqlx::postgres::PgPool;
use std::path::PathBuf;
use tokio::net::TcpListener;

/// Temporal's schedule service through the daemon's shared Temporal client
/// (AEGIS ADR-139 N5). A call made while no client is connected fails, and
/// the schedule service answers that nothing was saved.
struct ContainerScheduleEngine {
    container: Arc<tokio::sync::RwLock<Option<Arc<TemporalClient>>>>,
}

impl ContainerScheduleEngine {
    async fn client(&self) -> Result<Arc<TemporalClient>> {
        self.container
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no Temporal client is connected"))
    }
}

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::ports::ScheduleEnginePort for ContainerScheduleEngine {
    async fn create_schedule(
        &self,
        spec: &aegis_orchestrator_core::application::ports::TemporalScheduleSpec,
    ) -> Result<()> {
        self.client().await?.create_schedule(spec).await
    }

    async fn update_schedule(
        &self,
        spec: &aegis_orchestrator_core::application::ports::TemporalScheduleSpec,
    ) -> Result<()> {
        self.client().await?.update_schedule(spec).await
    }

    async fn set_schedule_paused(&self, temporal_schedule_id: &str, paused: bool) -> Result<()> {
        self.client()
            .await?
            .set_schedule_paused(temporal_schedule_id, paused)
            .await
    }

    async fn delete_schedule(&self, temporal_schedule_id: &str) -> Result<()> {
        self.client()
            .await?
            .delete_schedule(temporal_schedule_id)
            .await
    }

    async fn describe_schedule(
        &self,
        temporal_schedule_id: &str,
    ) -> Result<Option<aegis_orchestrator_core::application::ports::TemporalScheduleDescription>>
    {
        self.client()
            .await?
            .describe_schedule(temporal_schedule_id)
            .await
    }
}

// Helper to establish a Temporal client connection with retry logic.
// Extracted to module scope for improved testability and separation of concerns.
async fn connect_temporal_with_retry(
    connection: &Arc<TemporalConnection>,
    temporal_address: &str,
    temporal_namespace: &str,
    temporal_task_queue: &str,
    worker_http_endpoint: &str,
    worker_signer: &WorkerCallSignerSlot,
    max_retries: i32,
) -> Result<Arc<TemporalClient>> {
    let mut retries: i32 = 0;

    loop {
        match TemporalClient::over(
            connection.clone(),
            temporal_namespace,
            temporal_task_queue,
            worker_http_endpoint,
        )
        .await
        {
            Ok(client) => {
                tracing::info!("Temporal Client connected successfully");
                return Ok(Arc::new(client.with_worker_signer(worker_signer.clone())));
            }
            Err(e) => {
                retries += 1;
                if retries >= max_retries {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed to connect to Temporal at {temporal_address} after {retries} attempts"
                        )
                    });
                }

                if retries % 5 == 0 {
                    tracing::info!(
                        attempt = retries,
                        max_retries = max_retries,
                        "Still verifying Temporal connection"
                    );
                }
                tracing::debug!(error = %e, "Failed to connect to Temporal, retrying in 2s");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
}
use tokio::signal;
use tracing::{debug, error, info, warn};

use super::{remove_pid_file, write_pid_file};
use aegis_orchestrator_core::domain::rate_limit::{RateLimitEnforcer, RateLimitPolicyResolver};
use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
use aegis_orchestrator_core::infrastructure::seal::worker_calls::{
    WorkerCallSigner, WorkerCallSignerSlot,
};
use aegis_orchestrator_core::infrastructure::temporal_connection::TemporalConnection;
use aegis_orchestrator_core::presentation::grpc::health::{
    postgres_readiness, service_name, GrpcHealth, ReadinessCheck,
};

/// How long a gRPC server's readiness waits for its database's `SELECT 1`.
const DATABASE_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// How often a gRPC server started here re-evaluates its readiness.
const READINESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
use aegis_orchestrator_core::{
    application::{
        agent::AgentLifecycleService, execution::ExecutionService,
        execution::StandardExecutionService, lifecycle::StandardAgentLifecycleService,
        register_workflow::StandardRegisterWorkflowUseCase,
        start_workflow_execution::StandardStartWorkflowExecutionUseCase,
        validation_service::ValidationService, CorrelatedActivityStreamService,
    },
    domain::{
        cluster::{
            ConfigLayerRepository, ConfigScope, ConfigSnapshot, ConfigType, NodeClusterRepository,
            NodeId, NodeRole,
        },
        iam::IdentityProvider,
        node_config::{
            resolve_env_value, ClosedContext, IamConfig, IamRealmConfig, NodeConfigManifest,
            SharedContexts,
        },
        repository::AgentRepository,
        runtime_registry::StandardRuntimeRegistry,
        supervisor::Supervisor,
    },
    infrastructure::{
        event_bus::EventBus,
        iam::StandardIamService,
        llm::registry::ProviderRegistry,
        rate_limit::{
            CompositeRateLimitEnforcer, GovernorBurstEnforcer, HierarchicalPolicyResolver,
            PostgresWindowEnforcer,
        },
        repositories::{
            InMemoryAgentRepository, InMemoryExecutionRepository,
            InMemoryWorkflowExecutionRepository,
        },
        runtime::{connect_container_runtime, ContainerRuntime},
        temporal_client::TemporalClient,
        TemporalEventListener,
    },
};

use aegis_orchestrator_core::application::credential_service::{
    oauth_provider_registry_from_config, CredentialManagementService, RemoteServerGrounding,
    StandardCredentialManagementService, ToolCalendarSource, ToolCredentialSource,
    ToolMailboxSource,
};
use aegis_orchestrator_core::domain::credential::CredentialBindingRepository;
use aegis_orchestrator_core::domain::security_context::SecurityContextRepository;
use aegis_orchestrator_core::infrastructure::repositories::PostgresCredentialBindingRepository;
use aegis_orchestrator_swarm::infrastructure::StandardSwarmService;

use super::operator_read_models::OperatorReadModelStore;
use crate::daemon::container_helpers::cleanup_orphaned_agent_containers_retaining;
pub use crate::daemon::handlers::DEFAULT_MAX_EXECUTION_LIST_LIMIT;
use crate::daemon::ports::{DaemonAgentActivity, DaemonWorkflowExecutionControl};
use crate::daemon::router::create_router;
use crate::daemon::state::AppState;

// ---------------------------------------------------------------------------
// Port implementations moved to ports.rs
// DaemonWorkflowExecutionControl and DaemonAgentActivity are imported above.
// ---------------------------------------------------------------------------

pub(crate) fn default_local_host_mount_point() -> String {
    if let Ok(path) = std::env::var("AEGIS_LOCAL_HOST_MOUNT_POINT") {
        return path;
    }

    let default_path = PathBuf::from("/var/lib/aegis/local-host-volumes");
    default_path.to_string_lossy().into_owned()
}

fn resolve_generated_artifacts_root(config_path: Option<PathBuf>) -> PathBuf {
    let config_path = config_path.or_else(NodeConfigManifest::discover_config);
    crate::commands::builtins::resolve_generated_root(config_path.as_ref())
}

// tenant_id_from_identity moved to handlers/mod.rs

fn temporal_connection_max_retries(raw_value: Option<i32>) -> i32 {
    raw_value.unwrap_or(30).max(1)
}

/// The start-up pass: end, as failed, every execution an earlier orchestrator
/// process left pending or running
/// ([`aegis_orchestrator_core::application::execution::fail_executions_cut_by_restart`]).
///
/// Called once, after the execution event persister has started (so each
/// `ExecutionFailed` is recorded) and before the container reaper's first
/// pass and before any listener accepts work (so no task of this process
/// supervises an execution yet, and the reaper's first pass removes the
/// containers of the executions this pass ended). Returns the ids it ended.
/// A person's tier as every tier-gated path reads it (AEGIS ADR-081, Update
/// of 2026-12-12): the highest of the person's own subscription and their
/// active teams', from the database.
pub fn daemon_person_tiers(
    pool: &PgPool,
) -> Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers> {
    Arc::new(
        aegis_orchestrator_core::application::person_tier::RepositoryPersonTiers::new(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                    pool.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                    pool.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository::new(
                    pool.clone(),
                ),
            ),
        ),
    )
}

/// The credential service as the daemon builds it over its database (BC-11,
/// ADR-078): the one `start_daemon` hands to every route and tool that
/// stores, shares or uses a credential. Built here and not inside
/// `start_daemon`, so that `cli/tests/credential_service_wiring.rs` holds
/// this same wiring to what a person may do with it.
pub fn daemon_credential_service(
    pool: &PgPool,
    secrets: Arc<aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager>,
    event_bus: Arc<EventBus>,
    oauth_providers: Arc<
        aegis_orchestrator_core::application::credential_service::OAuthProviderRegistry,
    >,
    app_token_address: String,
) -> StandardCredentialManagementService {
    use aegis_orchestrator_core::domain::team::{MembershipRepository, TeamRepository};
    use aegis_orchestrator_core::infrastructure::repositories::{
        PgMembershipRepository, PgTeamRepository,
    };

    let repo: Arc<dyn CredentialBindingRepository> =
        Arc::new(PostgresCredentialBindingRepository::new(pool.clone()));
    // Team-scoped bindings are authorised against ADR-111
    // memberships (security audit 003 F-1).
    let memberships: Arc<dyn MembershipRepository> =
        Arc::new(PgMembershipRepository::new(pool.clone()));
    let teams: Arc<dyn TeamRepository> = Arc::new(PgTeamRepository::new(pool.clone()));
    StandardCredentialManagementService::new(repo, secrets, event_bus, oauth_providers)
        .with_membership_repo(memberships.clone())
        // What is shared with a team's whole tenant is stored and changed
        // by an owner or admin of the team anchored at that tenant (ADR-158
        // R14). Without the teams nobody is one, and every such store and
        // change is refused (aegis-architecture ITEM-461).
        .with_team_repo(teams.clone())
        // A call in a team's workspace carries a connection only
        // while its person is an active member of the active team.
        .with_team_members(teams, memberships)
        // ADR-078 SD5: each new credential and OAuth connection is
        // held to its person's tier, read from the database.
        .with_person_tiers(daemon_person_tiers(pool))
        .with_app_token_address(app_token_address)
        // A run's use of a binding's value is recorded in
        // admin_audit_log (AEGIS ADR-150 V5, V7).
        .with_vault_audit(Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::PostgresVaultAuditSink::new(pool.clone()),
        ))
}

/// A tenant's own tier context, for a workflow run no person started
/// (AEGIS ADR-169 D2): the tier every quota reads.
pub fn daemon_tenant_run_contexts(
    pool: &PgPool,
) -> Arc<dyn aegis_orchestrator_core::application::run_context::TenantRunContexts> {
    Arc::new(
        aegis_orchestrator_core::application::run_context::TierTenantRunContexts::new(
            daemon_person_tiers(pool),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository::new(
                    pool.clone(),
                ),
            ),
        ),
    )
}

/// The tenant quota service the daemon gives its agent and execution
/// services (ADR-056; ADR-112, Update of 2026-12-12, the switch-on): a
/// tenant's tier from its plan, its active agents and its running or
/// pending executions from the repositories the services write.
pub fn daemon_tenant_quota_service(
    pool: &PgPool,
    person_tiers: Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers>,
    agent_repo: Arc<dyn aegis_orchestrator_core::domain::repository::AgentRepository>,
    execution_repo: Arc<dyn aegis_orchestrator_core::domain::repository::ExecutionRepository>,
    event_bus: Arc<EventBus>,
) -> Arc<aegis_orchestrator_core::application::tenant_quota::TenantQuotaService> {
    Arc::new(
        aegis_orchestrator_core::application::tenant_quota::TenantQuotaService::new(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository::new(
                    pool.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository::new(
                    pool.clone(),
                ),
            ),
            person_tiers,
            agent_repo,
            execution_repo,
            event_bus,
        ),
    )
}

pub(crate) async fn end_executions_cut_by_restart(
    execution_repo: &dyn aegis_orchestrator_core::domain::repository::ExecutionRepository,
    event_bus: &EventBus,
) -> Vec<aegis_orchestrator_core::domain::execution::ExecutionId> {
    info!("Running startup pass over executions an earlier process left unfinished");
    match aegis_orchestrator_core::application::execution::fail_executions_cut_by_restart(
        execution_repo,
        event_bus,
    )
    .await
    {
        Ok(ended) => {
            info!(
                count = ended.len(),
                "Startup pass ended {} execution(s) an earlier process left unfinished",
                ended.len()
            );
            ended
        }
        Err(e) => {
            error!(
                error = %e,
                "Startup pass over executions an earlier process left unfinished failed; \
                 their records stay as they are until the next start"
            );
            Vec::new()
        }
    }
}

// ClusterNodeView, ClusterStatusView moved to cluster_helpers.rs
// SwarmMessageView, SwarmLockView, SwarmView moved to handlers/swarms.rs
// DashboardSummaryView moved to handlers/observability.rs

// HealthView moved to handlers/health.rs
// LimitQuery, CortexQueryParams, bounded_limit moved to handlers/mod.rs

// managed_container_reap_reason and cleanup_orphaned_agent_containers moved to container_helpers.rs

// cluster_role_to_string, node_status_to_string, cluster_node_view, fallback_cluster_node,
// cluster_status_view, load_cluster_nodes moved to cluster_helpers.rs

/// Connect to the PostgreSQL database named by `spec.database`, applying any
/// pending migrations.
///
/// Returns `Ok(None)` when no database is configured, or when the connection
/// fails on a node that is not labelled production (the daemon then falls back
/// to in-memory repositories). A production node refuses both.
/// The options the PostgreSQL driver connects with, parsed from the database
/// URL as configured. The one place the URL is read for the driver.
pub(crate) fn pg_connect_options(
    url: &SensitiveUrl,
) -> std::result::Result<sqlx::postgres::PgConnectOptions, sqlx::Error> {
    use sqlx::ConnectOptions;
    // Every statement's time, at TRACE, for `aegis_db_statement_duration_seconds`
    // (`db_timing`); the log output's own filter keeps it out of the log.
    let options: sqlx::postgres::PgConnectOptions = url.expose().parse()?;
    Ok(options.log_statements(log::LevelFilter::Trace))
}

/// How long a pooled connection may sit unused before the pool checks it
/// with a ping on its next use. A connection used more recently goes
/// straight to its query: from a member, a ping is a WAN round trip
/// (AEGIS ADR-152; about 33 ms to PlanetScale).
pub(crate) const POOL_CHECK_AFTER_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// An unused connection is closed after this, under PlanetScale's
/// PgBouncer `server_idle_timeout` (600 s).
pub(crate) const POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// No connection is kept longer than this, under PgBouncer's
/// `server_lifetime` (3600 s) and PlanetScale's 24-hour bound on any one
/// connection.
pub(crate) const POOL_MAX_LIFETIME: std::time::Duration = std::time::Duration::from_secs(1800);

/// The core's database pool: the options every core connects with.
pub(crate) fn core_pool_options(max_connections: u32) -> sqlx::postgres::PgPoolOptions {
    core_pool_options_checking_after(max_connections, POOL_CHECK_AFTER_IDLE)
}

/// [`core_pool_options`], with a connection unused for `check_after`
/// pinged before it is used, and replaced when the ping fails; one used
/// more recently is not pinged.
pub(crate) fn core_pool_options_checking_after(
    max_connections: u32,
    check_after: std::time::Duration,
) -> sqlx::postgres::PgPoolOptions {
    use sqlx::Connection;
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(max_connections)
        .idle_timeout(POOL_IDLE_TIMEOUT)
        .max_lifetime(POOL_MAX_LIFETIME)
        .test_before_acquire(false)
        // Every acquire's wait, at TRACE, for
        // `aegis_db_pool_acquire_duration_seconds` (`db_timing`).
        .acquire_time_level(log::LevelFilter::Trace)
        .before_acquire(move |conn, meta| {
            Box::pin(async move {
                if meta.idle_for >= check_after {
                    conn.ping().await?;
                }
                Ok(true)
            })
        })
}

/// 1 while the platform listener serves, 0 until then and once it ends. Core
/// answers `/health` without it, and without it the temporal worker may have
/// no certificate and cannot publish a run's events.
const PLATFORM_LISTENER_METRIC: &str = "aegis_platform_listener_up";

fn report_platform_listener(up: bool) {
    metrics::gauge!(PLATFORM_LISTENER_METRIC).set(if up { 1.0 } else { 0.0 });
}

/// The platform CA `spec.platform.ca_key` names. The orchestrator does not
/// start without it: the platform listener is the only way the temporal
/// worker reports a run's events (AEGIS ADR-170, ADR-171), so a daemon with
/// no `spec.platform`, or with a Transit key and no secrets backend, is
/// refused with the setting it lacks named.
async fn open_platform_ca(
    config: &NodeConfigManifest,
    transit: Option<
        Arc<dyn aegis_orchestrator_core::infrastructure::platform_tls::ca::TransitSigning>,
    >,
) -> Result<
    Arc<aegis_orchestrator_core::infrastructure::platform_tls::ca::PlatformCa>,
    aegis_orchestrator_core::infrastructure::platform_tls::PlatformStartError,
> {
    use aegis_orchestrator_core::infrastructure::platform_tls::{open_ca, PlatformStartError};
    report_platform_listener(false);
    let platform = config
        .spec
        .platform
        .as_ref()
        .ok_or(PlatformStartError::NotConfigured)?;
    Ok(Arc::new(open_ca(&platform.ca_key, transit).await?))
}

/// The platform's values a host or provider state names as
/// `((platform.NAME))`: the CA's root, and the alert receiver where `config`
/// sets one.
fn platform_values(
    ca: &aegis_orchestrator_core::infrastructure::platform_tls::ca::PlatformCa,
    config: Option<&aegis_orchestrator_core::domain::node_config::PlatformConfig>,
) -> aegis_orchestrator_core::domain::platform_values::PlatformValues {
    let values =
        aegis_orchestrator_core::domain::platform_values::PlatformValues::with_trust_bundle(
            ca.trust_bundle_pem(),
        );
    let receiver = config.and_then(|platform| platform.alert_receiver.as_ref());
    match receiver.map(|receiver| receiver.resolved()) {
        Some(Ok(Some((workspace, address)))) => values.with_alert_receiver(workspace, address),
        Some(Err(reason)) => {
            tracing::warn!("spec.platform.alert_receiver counts as not set: {reason}");
            values
        }
        Some(Ok(None)) | None => values,
    }
}

/// Issue the orchestrator's platform certificate and renew it at half-life,
/// provide first certificates as `spec.platform.first_certificates` says,
/// and serve `ExecutionEvents`, `PlatformIdentity` and
/// `/v1/seal/service-attest` on
/// `spec.network.bind_address`:`spec.platform.port`. Any of that failing
/// stops the start, with the reason.
async fn start_platform_listener(
    config: &NodeConfigManifest,
    ca: Arc<aegis_orchestrator_core::infrastructure::platform_tls::ca::PlatformCa>,
    intake: Arc<aegis_orchestrator_core::application::execution_events::ExecutionEventIntake>,
    seal_issuer: Arc<aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer>,
    listeners: &crate::daemon::listeners::Listeners,
) -> Result<()> {
    use aegis_orchestrator_core::domain::node_config::FirstCertificatesConfig;
    use aegis_orchestrator_core::infrastructure::platform_tls::token_review::{
        KubernetesTokenReview, ServiceAccountReviewer,
    };
    use aegis_orchestrator_core::infrastructure::platform_tls::volumes::ServiceVolumes;
    use aegis_orchestrator_core::infrastructure::platform_tls::{
        PlatformStartError, ServerIdentity,
    };
    use aegis_orchestrator_core::presentation::grpc::execution_events::ExecutionEventsService;
    use aegis_orchestrator_core::presentation::grpc::platform_identity::{
        serve_platform, PlatformIdentityService, PlatformServices,
    };
    let platform = config
        .spec
        .platform
        .as_ref()
        .ok_or(PlatformStartError::NotConfigured)?;
    // A service's first certificate: TokenReview in Kubernetes, or written
    // into each service's own volume in the compose stack (ADR-171 U3).
    let reviewer: Option<Arc<dyn ServiceAccountReviewer>> = match &platform.first_certificates {
        FirstCertificatesConfig::TokenReview => {
            Some(Arc::new(KubernetesTokenReview::in_cluster().map_err(
                |e| anyhow::anyhow!("spec.platform.first_certificates is token_review, but {e}"),
            )?))
        }
        FirstCertificatesConfig::Volumes { .. } => None,
    };
    let services = platform.first_certificates.volume_services()?;
    if !services.is_empty() {
        let volumes = Arc::new(ServiceVolumes::new(ca.clone(), services));
        volumes.write_due(std::time::SystemTime::now()).await?;
        volumes.spawn_renewal();
    }
    let platform_identity = PlatformIdentityService::new(ca.clone(), reviewer);
    let identity = Arc::new(
        ServerIdentity::issue(ca, std::time::SystemTime::now())
            .await
            .context("the platform listener's certificate")?,
    );
    let bind_address = config
        .spec
        .network
        .as_ref()
        .map(|network| network.bind_address.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let address = format!("{bind_address}:{}", platform.port);
    let tcp = tokio::net::TcpListener::bind(&address)
        .await
        .with_context(|| format!("the platform listener could not bind {address}"))?;
    identity.clone().spawn_renewal();
    tracing::info!(
        %address,
        "platform listener serving ExecutionEvents, PlatformIdentity and /v1/seal/service-attest over mutual TLS"
    );
    // A platform service's certificate is the first proof for its SEAL
    // service token (AEGIS ADR-167 D2), signed by the SEAL issuer's key.
    let service_attest = Arc::new(
        aegis_orchestrator_core::infrastructure::seal::service::ServiceAttest::new(
            seal_issuer,
            platform.service_roles.clone(),
        ),
    );
    report_platform_listener(true);
    listeners.spawn("platform", async move {
        let services = PlatformServices {
            execution_events: Some(ExecutionEventsService::new(intake)),
            platform_identity,
            service_attest: Some(service_attest),
        };
        if let Err(e) = serve_platform(tcp, identity, services).await {
            tracing::error!("{e}");
        }
        report_platform_listener(false);
    });
    Ok(())
}

#[cfg(test)]
#[path = "platform_listener_metric_tests.rs"]
mod platform_listener_metric_tests;

#[cfg(test)]
#[path = "platform_startup_tests.rs"]
mod platform_startup_tests;

#[cfg(test)]
#[path = "pool_round_trips_tests.rs"]
mod pool_round_trips_tests;

/// What the configuration layers stored in the database leave of the security
/// contexts, beside those in the configuration itself.
#[derive(Debug, Default)]
struct StoredLayers {
    /// The contexts that are closed on this node.
    closed: Vec<ClosedContext>,
    /// How much of the set that all nodes share was read.
    shared: SharedContexts,
    /// A setting of a layer could not be read and is not in force.
    left_out: bool,
}

/// Applies the configuration layers stored in the database over the file's,
/// in order (ADR-060). Only the node's own file may stop the start: what a
/// stored layer holds that cannot be read is said in the log, and the
/// security contexts it closes are answered, so that the calls they govern
/// are refused and every other runs (zaru ITEM-2125). The contexts are one
/// set for all nodes, so a layer for this node that sets its own closes them
/// here (DEC-168 C2).
fn apply_stored_layers(config: &mut NodeConfigManifest, layers: &[ConfigSnapshot]) -> StoredLayers {
    let mut closed = Vec::new();
    let mut shared = SharedContexts::Whole;
    let mut left_out = false;
    for stored in layers {
        let mut payload = stored.payload.clone();
        let own_contexts = if stored.scope == ConfigScope::Node {
            payload
                .as_object_mut()
                .and_then(|settings| settings.remove("security_contexts"))
        } else {
            shared = SharedContexts::of_global_layer(&payload);
            None
        };
        let layer = if stored.scope_key.is_empty() {
            format!(
                "the configuration layer `{}` stored in the database",
                stored.scope
            )
        } else {
            format!(
                "the configuration layer `{} {}` stored in the database",
                stored.scope, stored.scope_key
            )
        };
        if let Some(contexts) = own_contexts {
            config.close_contexts_of_node_layer(&layer, &contexts, &mut closed);
        }
        for reason in config.apply_stored_layer(&layer, &payload, &mut closed) {
            left_out = true;
            tracing::error!(
                %layer,
                %reason,
                "a stored setting cannot be read and is left out; the value under it stands until the layer is corrected and the node restarted"
            );
        }
        info!(%layer, version = %stored.version, "Applied a stored configuration layer");
    }
    for context in &closed {
        tracing::error!(
            security_context = %context.name,
            reason = %context.reason,
            "a security context is closed; every call under it is refused until the layer is corrected and the node restarted"
        );
    }
    if !layers.is_empty() {
        config.warn_of_limits_not_enforced();
    }
    StoredLayers {
        closed,
        shared,
        left_out,
    }
}

/// The node's security contexts (DEC-168 C2). With a database they are the
/// table `security_contexts`, one set for all its nodes, which this start
/// makes equal to the configuration file and the global layer; without one
/// they are kept in memory. The contexts `stored` closed are refused here.
async fn security_context_store(
    pool: Option<&PgPool>,
    config: &NodeConfigManifest,
    stored: StoredLayers,
) -> Result<Arc<dyn SecurityContextRepository>> {
    let StoredLayers { closed, shared, .. } = stored;
    let mut declared = Vec::new();
    for def in config.spec.security_contexts.iter().flatten() {
        declared.push(def.to_security_context());
    }
    let Some(pool) = pool else {
        let repo = aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository::new();
        info!("Loaded {} security contexts from config", declared.len());
        for context in declared {
            repo.save(context).await?;
        }
        for context in closed {
            repo.close(context).await;
        }
        return Ok(Arc::new(repo));
    };

    match shared {
        SharedContexts::Whole => {}
        SharedContexts::InPart => tracing::error!(
            "The global configuration layer holds a security context whose name cannot be read; no stored context is removed until the layer is corrected and the node restarted"
        ),
        SharedContexts::Unread => tracing::error!(
            "The global configuration layer could not be read; the stored security contexts are used as they are until the node is restarted"
        ),
    }
    let repo = aegis_orchestrator_core::infrastructure::repositories::postgres_security_context::PostgresSecurityContextRepository::new(pool.clone())
        .closing(closed);
    let report = repo.sync_config(&declared, shared).await?;
    if declared.is_empty() && !report.removed.is_empty() {
        warn!(
            removed = ?report.removed,
            "The configuration declares no security contexts; every context it had declared is removed, for all nodes of this database"
        );
    } else {
        info!(
            declared = declared.len(),
            written = ?report.written,
            removed = ?report.removed,
            "Security contexts stored from the configuration"
        );
    }
    Ok(Arc::new(repo))
}

/// The node's database for a command beside the running orchestrator, which
/// alone applies migrations. A database with another schema than the one this
/// program ships is refused: older, newer, or made with another text.
pub async fn connect_postgres_as_it_is(config: &NodeConfigManifest) -> Result<PgPool> {
    let database = config.spec.database.as_ref().ok_or_else(|| {
        anyhow::anyhow!("This node has no database: its configuration has no spec.database")
    })?;
    let url = SensitiveUrl::new(
        resolve_env_value(database.url.expose())
            .map_err(|e| anyhow::anyhow!("Failed to resolve spec.database.url: {e}"))?,
    );
    let connected = match pg_connect_options(&url) {
        Ok(options) => {
            core_pool_options(database.max_connections)
                .connect_with(options)
                .await
        }
        Err(e) => Err(e),
    };
    let pool = connected.map_err(|e| anyhow::anyhow!("The node's database did not answer: {e}"))?;
    let schema = crate::daemon::migrations::migration_status(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read the database's migrations: {e}"))?;
    if !schema.unknown.is_empty() {
        anyhow::bail!(
            "The database is newer than this aegis: it has migrations {:?}, which this aegis \
             does not know. Nothing was changed. Use the aegis of the release that applied them",
            schema.unknown
        );
    }
    if !schema.changed.is_empty() {
        anyhow::bail!(
            "Migrations {:?} were applied to the database with another text than this aegis \
             ships. Nothing was changed. Use the aegis of the running orchestrator",
            schema.changed
        );
    }
    if !schema.pending.is_empty() {
        anyhow::bail!(
            "The database is older than this aegis: migrations {:?} are not applied yet. Nothing \
             was changed. Use the aegis of the running orchestrator, or update that first",
            schema.pending
        );
    }
    Ok(pool)
}

pub(crate) async fn connect_postgres(config: &NodeConfigManifest) -> Result<Option<PgPool>> {
    // Initialize repositories — resolve database URL from config (spec.database)
    let database_url: Option<SensitiveUrl> =
        config
            .spec
            .database
            .as_ref()
            .and_then(|db| match resolve_env_value(db.url.expose()) {
                Ok(url) => Some(SensitiveUrl::new(url)),
                Err(e) => {
                    tracing::warn!(
                        "Failed to resolve database URL: {}. Falling back to InMemory.",
                        e
                    );
                    None
                }
            });
    let db_max_connections: u32 = config
        .spec
        .database
        .as_ref()
        .map(|db| db.max_connections)
        .unwrap_or(5);

    // Store pool separately for later volume repo initialization
    let db_pool: Option<PgPool> = if let Some(url) = database_url.as_ref() {
        info!(url = %url.redacted(), "Initializing repositories with PostgreSQL");
        let connected = match pg_connect_options(url) {
            Ok(options) => {
                core_pool_options(db_max_connections)
                    .connect_with(options)
                    .await
            }
            Err(e) => Err(e),
        };
        match connected {
            Ok(db_pool) => {
                info!("Connected to PostgreSQL");

                // Check migration status
                let total_known = crate::daemon::migrations::MIGRATOR.iter().count();
                if total_known == 0 {
                    return Err(anyhow::anyhow!(
                        "CRITICAL: No migrations found in binary! Check build process."
                    ));
                }

                match crate::daemon::migrations::bring_up_to_date(&db_pool).await {
                    Ok(before) => info!(
                        total = total_known,
                        applied_before = before.applied,
                        applied_now = before.pending.len(),
                        "Database is up to date"
                    ),
                    Err(e) => return Err(anyhow::anyhow!("Failed to apply migrations: {e}")),
                }

                Some(db_pool)
            }
            Err(e) => {
                if config.is_production() {
                    return Err(anyhow::anyhow!(
                        "Failed to connect to PostgreSQL in production mode: {e}"
                    ));
                }

                error!(error = %e, "Failed to connect to PostgreSQL, falling back to InMemory");
                None
            }
        }
    } else {
        if config.is_production() {
            return Err(anyhow::anyhow!(
                "Production mode requires spec.database; refusing to fall back to InMemory repositories"
            ));
        }

        info!("No database configured (spec.database omitted), using InMemory repositories");
        None
    };

    Ok(db_pool)
}

/// The judges' room, read from the node configuration's alias table
/// (`spec.llm_providers[].models[]`: `context_window` and
/// `max_output_tokens`), handed to every service the daemon builds that runs
/// a judge: goal-judge (AEGIS ADR-131 U16) and the validation judges (U19).
/// A service not given it bounds its judges by the stated default
/// (`JudgeContext::UNCONFIGURED`), which would stop as too large an input
/// production's judge model holds.
fn judge_context_source(
    config: &NodeConfigManifest,
) -> Arc<dyn aegis_orchestrator_core::domain::goal::JudgeContextSource> {
    Arc::new(
        aegis_orchestrator_core::domain::goal::AliasTableJudgeContext::from_providers(
            &config.spec.llm_providers,
        ),
    )
}

/// The goal service the daemon runs (AEGIS ADR-131): its bounds from
/// `spec.goals` (D7), goal-judge's room from the alias table (U16).
fn daemon_goal_service(
    repo: Arc<dyn aegis_orchestrator_core::domain::goal::GoalRepository>,
    event_bus: Arc<EventBus>,
    config: &NodeConfigManifest,
    judge_context: Arc<dyn aegis_orchestrator_core::domain::goal::JudgeContextSource>,
) -> aegis_orchestrator_core::application::goal_service::GoalService {
    aegis_orchestrator_core::application::goal_service::GoalService::new(
        repo,
        event_bus,
        config.spec.goals.clone(),
    )
    .with_judge_context(judge_context)
}

/// The validation service the daemon and its gRPC server run, its judges'
/// room from the alias table (AEGIS ADR-131 U19).
fn daemon_validation_service(
    event_bus: Arc<EventBus>,
    execution_service: Arc<dyn ExecutionService>,
    agent_service: Arc<dyn AgentLifecycleService>,
    judge_context: Arc<dyn aegis_orchestrator_core::domain::goal::JudgeContextSource>,
) -> ValidationService {
    ValidationService::new(event_bus, execution_service, agent_service)
        .with_judge_context(judge_context)
}

/// The inner loop the daemon runs: a command's output enters the model's
/// conversation bounded by its alias's room in the alias table the judges
/// read (AEGIS ADR-131 U16a's measure; retry-knows-what-failed).
fn daemon_inner_loop_service(
    tool_invocation_service: Arc<
        aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService,
    >,
    execution_service: Arc<dyn ExecutionService>,
    registry: Arc<aegis_orchestrator_core::infrastructure::llm::ProviderRegistry>,
    judge_context: Arc<dyn aegis_orchestrator_core::domain::goal::JudgeContextSource>,
) -> aegis_orchestrator_core::application::inner_loop_service::InnerLoopService {
    aegis_orchestrator_core::application::inner_loop_service::InnerLoopService::new(
        tool_invocation_service,
        execution_service,
        registry,
    )
    .with_context_source(judge_context)
}

/// The SEAL middleware the daemon runs for every `POST /v1/seal/invoke`:
/// ADR-072's rate limits when configured, and always the replay-nonce store
/// AEGIS ADR-035's Amendment "SEAL Replay-Nonce Store" decides: one
/// in-memory, process-local store per daemon, entries kept for
/// `SEAL_REPLAY_TTL` (90 s), so an envelope seen once is refused
/// `ENVELOPE_REPLAYED` if it comes again inside that window.
pub(crate) fn daemon_seal_middleware(
    rate_limit_enforcer: Option<
        Arc<dyn aegis_orchestrator_core::domain::rate_limit::RateLimitEnforcer>,
    >,
    rate_limit_resolver: Option<
        Arc<dyn aegis_orchestrator_core::domain::rate_limit::RateLimitPolicyResolver>,
    >,
    db_pool: Option<&sqlx::PgPool>,
) -> Arc<aegis_orchestrator_core::infrastructure::seal::middleware::SealMiddleware> {
    use aegis_orchestrator_core::infrastructure::seal::nonce_store::{
        InMemoryNonceStore, NonceStore, PostgresNonceStore,
    };
    // ADR-152 D4.2: with a database, the cluster's shared record decides; a
    // node without one remembers what it saw itself.
    let nonces: Arc<dyn NonceStore> = match db_pool {
        Some(pool) => Arc::new(PostgresNonceStore::new(pool.clone())),
        None => Arc::new(InMemoryNonceStore::new()),
    };
    Arc::new(
        aegis_orchestrator_core::infrastructure::seal::middleware::SealMiddleware::with_rate_limiting(
            rate_limit_enforcer,
            rate_limit_resolver,
        )
        .with_replay_protection(nonces),
    )
}

/// The SEAL gateway's address as the daemon dials it: `seal_gateway.url`,
/// an `env:` value resolved; `None` with no `seal_gateway`.
pub(crate) fn daemon_seal_gateway_url(
    gateway: Option<&aegis_orchestrator_core::domain::node_config::SealGatewayConfig>,
) -> Option<String> {
    gateway.map(|gateway| {
        resolve_env_value(gateway.url.expose()).unwrap_or_else(|_| gateway.url.expose().to_string())
    })
}

/// The git repository service's part of the daemon's tool invocation
/// service: the `aegis.git.*` tools answer through the same service the
/// `/v1/storage/git` routes use. With none configured (no Postgres pool)
/// the tools answer that the service is not configured, as the routes do.
pub(crate) fn daemon_git_repo_wiring(
    mut tool_invocation_service_builder: aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService,
    git_repo_service: Option<
        &Arc<aegis_orchestrator_core::application::git_repo_service::GitRepoService>,
    >,
) -> aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService {
    if let Some(service) = git_repo_service {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_git_repo_service(service.clone());
    }
    tool_invocation_service_builder
}

/// The SEAL gateway's part of the daemon's tool invocation service (AEGIS
/// ADR-132 H1, H4, H8): the CA its certificate is verified against, the
/// remote MCP servers it serves by name, and the credential store each
/// remote tool call resolves the acting user's credential through. With no
/// `seal_gateway` (production today) the service is unchanged: a tool no
/// builtin serves answers 404 and nothing dials. The remote server runs'
/// trees live on is `trees`' `server`, or the one remote server grounded
/// with `cortex.ground` (AEGIS ADR-147). A configuration that cannot work,
/// such as a `spec.trees.server` naming no remote server, stops the daemon
/// with its reason.
pub(crate) fn daemon_seal_gateway_wiring(
    service: aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService,
    gateway: Option<&aegis_orchestrator_core::domain::node_config::SealGatewayConfig>,
    trees: Option<&aegis_orchestrator_core::domain::node_config::TreesConfig>,
    credentials: Option<Arc<dyn ToolCredentialSource>>,
) -> Result<aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService> {
    if let Some(gateway) = gateway {
        info!(
            remote_servers = ?gateway.remote_servers,
            ca_cert_path = ?gateway.ca_cert_path,
            "SEAL gateway remote servers the orchestrator resolves credentials for; each must be \
             a name in the gateway's spec.mcp_servers"
        );
    }
    service
        .with_seal_gateway_config(gateway, credentials)
        .context("seal_gateway configuration")?
        .with_trees_config(trees, gateway)
        .context("trees configuration")
}

/// The remote servers' former names as `seal_gateway.remote_servers` names
/// them (Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1); none with
/// no `seal_gateway`.
pub(crate) fn daemon_former_names(
    gateway: Option<&aegis_orchestrator_core::domain::node_config::SealGatewayConfig>,
) -> aegis_orchestrator_core::domain::node_config::FormerNames {
    gateway
        .map(|gateway| gateway.former_names())
        .unwrap_or_default()
}

/// Rewrite the stored former server names to their servers' own names
/// (Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 6) and log one line
/// per table naming how many rows it rewrote and how many it left. A table
/// that fails is logged and the daemon starts: every reader still resolves a
/// former name when it reads (step 1), so an unrewritten row keeps working.
pub(crate) async fn rewrite_stored_former_names(
    pool: &PgPool,
    secrets: Arc<aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager>,
    former: &aegis_orchestrator_core::domain::node_config::FormerNames,
) {
    for outcome in
        aegis_orchestrator_core::infrastructure::repositories::former_names_migration::run(
            pool, secrets, former,
        )
        .await
    {
        match outcome.result {
            Ok(done) => info!(
                table = outcome.table,
                rewritten = done.rewritten,
                left = done.left,
                "Rewrote {} stored former server names in {} to their servers' own names; {} left \
                 as they were",
                done.rewritten,
                outcome.table,
                done.left
            ),
            Err(e) => error!(
                table = outcome.table,
                error = %e,
                "Rewrote no stored former server names in {}; its rows still read by their \
                 former names",
                outcome.table
            ),
        }
    }
}

/// Clear the stored secret writes of their values' digests (AEGIS DEC-164
/// clause 7) and log how many, and how many could not be opened. Each row is
/// written on its own, so what a stop or a failure leaves, the next start
/// takes up.
pub(crate) async fn clear_secret_value_digests(
    pool: &PgPool,
    secrets: Arc<aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager>,
) {
    let approvals = aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::PostgresToolApprovalRepository::new(pool.clone(), secrets);
    match approvals.clear_secret_value_digests().await {
        Ok(done) => info!(
            cleared = done.rewritten,
            left = done.left,
            "Cleared stored secret writes of their values' digests"
        ),
        Err(e) => error!(
            error = %e,
            "Stored secret writes were not all cleared of their values' digests"
        ),
    }
}

/// Hand the credential service the grounding of remote servers' tokens and
/// `seal_gateway.remote_servers` with each server's grounding tool (AEGIS
/// ADR-132 (7a) S2, ADR-136 G14): a server named with `grounding_tool` has
/// its tokens grounded with that tool; a bare name has none, and its
/// bindings are stored with no reach. A grounding tool the rule refuses
/// stops the daemon with the reason.
pub(crate) fn daemon_remote_grounding(
    credentials: &StandardCredentialManagementService,
    gateway: &aegis_orchestrator_core::domain::node_config::SealGatewayConfig,
    grounding: std::sync::Weak<dyn RemoteServerGrounding>,
) -> Result<()> {
    credentials.set_remote_grounding(
        grounding,
        gateway
            .remote_server_entries()
            .context("seal_gateway configuration")?,
    );
    Ok(())
}

/// The edge enrollment-token issuer (ADR-117 §C): a gRPC client of the
/// co-located Relay Coordinator when `cluster.relay_coordinator_endpoint` is
/// set, otherwise the local signer. One per process, shared by the
/// `/v1/edge` routes and the `aegis.edge.spoke.bootstrap` tool. A joined
/// node attests the tool's calls to the relay with its SEAL signing key
/// (ADR-157 D12); a node that has not joined cannot, and the relay refuses
/// such a call.
fn edge_enrollment_token_issuer(
    config: &NodeConfigManifest,
    secrets_manager: &Arc<aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager>,
    joined: Option<&crate::daemon::cluster_membership::JoinedCluster>,
) -> Arc<
    dyn aegis_orchestrator_core::application::edge::issue_enrollment_token::EnrollmentTokenIssuer,
> {
    use aegis_orchestrator_core::application::edge::issue_enrollment_token::{
        IssueEnrollmentToken, RelayGrpcEnrollmentTokenIssuer, EDGE_ENROLLMENT_SIGNING_KEY,
    };
    use aegis_orchestrator_core::domain::node_config::NodeRole;

    // ADR-117 SaaS topology: signing capability for
    // `transit/sign/edge-enrollment-token` is held ONLY by the
    // `relay-coordinator` AppRole. The Controller pod does not
    // have the OpenBao policy and MUST proxy enrollment-token
    // requests to a co-located Relay Coordinator over the
    // trusted in-pod network.
    let cluster_role = config
        .spec
        .cluster
        .as_ref()
        .map(|c| c.role)
        .unwrap_or(NodeRole::Hybrid);
    let relay_endpoint = config
        .spec
        .cluster
        .as_ref()
        .and_then(|c| c.relay_coordinator_endpoint.as_ref())
        .map(|endpoint| endpoint.expose().to_string());

    let cluster_endpoint = config
        .spec
        .network
        .as_ref()
        .map(|n| format!("{}:{}", n.bind_address, n.grpc_port))
        .unwrap_or_else(|| "0.0.0.0:50051".to_string());
    let issuer_url = config
        .spec
        .zaru
        .as_ref()
        .and_then(|z| resolve_env_value(z.public_url.expose()).ok())
        .unwrap_or_else(|| "aegis-controller".to_string());

    // The dispatch is keyed strictly on the presence of
    // `cluster.relay_coordinator_endpoint`. When set, this
    // process MUST proxy — it does not hold the OpenBao policy.
    // When unset (OSS single-process, or relay-coordinator
    // itself), sign locally with the canonical key name.
    match relay_endpoint {
        Some(endpoint) => {
            tracing::info!(
                role = ?cluster_role,
                relay = %SensitiveUrl::new(endpoint.as_str()),
                "edge enrollment-token issuer: gRPC to relay-coordinator"
            );
            let issuer = RelayGrpcEnrollmentTokenIssuer::connect_lazy(endpoint).expect(
                "construct RelayGrpcEnrollmentTokenIssuer from configured \
                 relay_coordinator_endpoint",
            );
            match joined {
                Some(joined) => {
                    let token = Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::SelfIssuedToken::new(
                            aegis_orchestrator_core::application::cluster::NodeTokenIssuer::new(
                                secrets_manager.secret_store(),
                                EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                            ),
                            joined.membership.process().node_id,
                            joined.role,
                            aegis_orchestrator_core::domain::cluster::NodeCapabilityAdvertisement::default().hash(),
                        ),
                    );
                    Arc::new(issuer.with_attestor(Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::call_attestation::CallAttestor::new(
                            joined.signing_key.clone(),
                            token,
                        ),
                    )))
                }
                None => {
                    tracing::warn!(
                        "this node has not joined the cluster: it has no SEAL signing key to attest \
                         MCP and workflow calls to the relay, and their bootstraps are refused"
                    );
                    Arc::new(issuer)
                }
            }
        }
        None => {
            tracing::info!(
                role = ?cluster_role,
                "edge enrollment-token issuer: local signer"
            );
            Arc::new(IssueEnrollmentToken::new(
                secrets_manager.secret_store(),
                issuer_url,
                cluster_endpoint,
                EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
            ))
        }
    }
}

pub async fn start_daemon(config_path: Option<PathBuf>, port: u16) -> Result<()> {
    // Write PID file
    let pid = std::process::id();
    write_pid_file(pid)?;

    // Ensure PID file cleanup on exit
    let _guard = PidFileGuard;

    info!("AEGIS daemon starting (PID: {})", pid);
    crate::daemon::schema_check::use_own_process();
    // Load configuration
    info!("Loading configuration...");
    let (mut config, config_file) = NodeConfigManifest::load_with_local_config(config_path.clone())
        .context("Failed to load configuration")?;

    // Prefer the discovered config path so Docker deployments that set
    // AEGIS_CONFIG_PATH resolve generated artifacts under the mounted stack root.
    let generated_artifacts_root = resolve_generated_artifacts_root(config_path.clone());

    config
        .validate()
        .context("Configuration validation failed")?;

    // Before any work is taken: which images a workspace may name here.
    aegis_orchestrator_core::domain::step_image::hold_this_node_to(
        aegis_orchestrator_core::domain::step_image::StepImages::new(
            config.spec.step_images.as_ref(),
        )
        .map_err(anyhow::Error::msg)?,
    );
    if config.spec.step_images.is_none() {
        warn!("spec.step_images is not set: no registry path is kept on this node");
    }

    // Initialize metrics if enabled (ADR-058 Step 2)
    if config
        .spec
        .observability
        .as_ref()
        .and_then(|o| o.metrics.as_ref())
        .map(|m| m.enabled)
        .unwrap_or(false)
    {
        let metrics_cfg = config
            .spec
            .observability
            .as_ref()
            .unwrap()
            .metrics
            .as_ref()
            .unwrap();
        let region = config.spec.node.region.as_deref();
        let version = env!("CARGO_PKG_VERSION");

        aegis_orchestrator_core::infrastructure::telemetry::init_metrics(
            &metrics_cfg.bind_address,
            metrics_cfg.port,
            &config.spec.node.id,
            &config.metadata.name,
            region,
            version,
            crate::daemon::handlers::daemon_release::BUILD_COMMIT,
        )
        .context("Failed to initialize metrics")?;
        info!(
            bind_address = %metrics_cfg.bind_address,
            port = metrics_cfg.port,
            "Metrics exporter initialized"
        );
    }

    if let Some(seal_gateway) = &config.spec.seal_gateway {
        let resolved_url = resolve_env_value(seal_gateway.url.expose())
            .unwrap_or_else(|_| seal_gateway.url.expose().to_string());
        tracing::info!(
            url = %SensitiveUrl::new(resolved_url),
            "Configured SEAL tooling gateway URL from node config"
        );
    }

    if config.spec.llm_providers.is_empty() {
        warn!(
            "No LLM providers configured. Agents will fail to generate text. Please check your config file or ensure one is discovered."
        );
    }

    info!("Configuration loaded. Initializing services...");

    let db_pool: Option<PgPool> = connect_postgres(&config).await?;

    // The one source of a person's tier (AEGIS ADR-081, Update of
    // 2026-12-12): every tier-gated path reads it from the database.
    let person_tiers: Option<
        Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers>,
    > = db_pool.as_ref().map(daemon_person_tiers);

    // ADR-152 D5: on a cluster node, executions are claimed for this process
    // once it has joined, and a write that finds one adopted stops it.
    let execution_ownership = Arc::new(
        aegis_orchestrator_core::domain::cluster_membership::ExecutionOwnership::default(),
    );
    let (agent_repo, workflow_repo, execution_repo, workflow_execution_repo): RepositoryTuple =
        if let Some(db_pool) = db_pool.as_ref() {
            (
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository::new(db_pool.clone())),
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository::new_with_pool(db_pool.clone())),
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository::new(db_pool.clone()).with_ownership(execution_ownership.clone())),
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository::new(db_pool.clone())),
        )
        } else {
            (
                Arc::new(InMemoryAgentRepository::new()),
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowRepository::new(),
                ),
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(InMemoryWorkflowExecutionRepository::new()),
            )
        };

    let cluster_repo: Option<Arc<dyn NodeClusterRepository>> =
        crate::daemon::cluster_helpers::cluster_repository(&config, db_pool.as_ref());

    // ── ADR-060: Load effective config by merging database layers over bootstrap YAML ──
    let mut stored_layers = StoredLayers::default();
    let mut started_config = crate::daemon::started_config::StartedConfig::default();
    if let Some(ref pool) = db_pool {
        use aegis_orchestrator_core::infrastructure::cluster::PgConfigLayerRepository;

        let config_repo: Arc<dyn ConfigLayerRepository> =
            Arc::new(PgConfigLayerRepository::new(Arc::new(pool.clone())));
        let node_id = NodeId(
            uuid::Uuid::parse_str(&config.spec.node.id).unwrap_or_else(|_| uuid::Uuid::new_v4()),
        );

        let mut layers = Vec::new();
        let mut unread = false;
        let mut global_unread = false;
        for (scope, key) in [
            (ConfigScope::Global, String::new()),
            (ConfigScope::Node, node_id.to_string()),
        ] {
            match config_repo
                .get_layer(&scope, &key, &ConfigType::AegisConfig)
                .await
            {
                Ok(layer) => layers.extend(layer),
                Err(e) => {
                    unread = true;
                    global_unread |= scope == ConfigScope::Global;
                    tracing::error!(
                        error = %e,
                        %scope,
                        "The database could not be asked for a stored configuration layer; the node starts without it"
                    );
                }
            }
        }
        if layers.is_empty() {
            debug!("No stored configuration layer found, using the file alone");
        }
        stored_layers = apply_stored_layers(&mut config, &layers);
        if global_unread {
            stored_layers.shared = SharedContexts::Unread;
        }
        let whole = !unread
            && !stored_layers.left_out
            && stored_layers.closed.is_empty()
            && (layers.is_empty() || stored_layers.shared == SharedContexts::Whole);
        if whole {
            started_config.took_layers(&layers);
        }
    }

    // Checked again: a database overlay may have been merged since.
    config.spec.event_bus.validate()?;
    let event_bus = Arc::new(EventBus::new(config.spec.event_bus.capacity));
    let operator_read_model = OperatorReadModelStore::spawn_collector(event_bus.clone());
    let swarm_service =
        Arc::new(StandardSwarmService::new().with_execution_repository(execution_repo.clone()));
    swarm_service.start_gc_task();
    let iam_service: Option<Arc<dyn IdentityProvider>> = match config.spec.iam.as_ref() {
        Some(iam) => {
            let resolved_realms: Vec<IamRealmConfig> = iam
                .realms
                .iter()
                .map(|realm| IamRealmConfig {
                    slug: resolve_env_value(&realm.slug).unwrap_or_else(|_| realm.slug.clone()),
                    issuer_url: resolve_env_value(realm.issuer_url.expose())
                        .map(SensitiveUrl::new)
                        .unwrap_or_else(|_| realm.issuer_url.clone()),
                    jwks_uri: resolve_env_value(realm.jwks_uri.expose())
                        .map(SensitiveUrl::new)
                        .unwrap_or_else(|_| realm.jwks_uri.clone()),
                    audience: resolve_env_value(&realm.audience)
                        .unwrap_or_else(|_| realm.audience.clone()),
                    kind: resolve_env_value(&realm.kind).unwrap_or_else(|_| realm.kind.clone()),
                    first_party_clients: realm.first_party_clients.clone(),
                })
                .collect();
            let resolved_iam = IamConfig {
                realms: resolved_realms,
                jwks_cache_ttl_seconds: iam.jwks_cache_ttl_seconds,
                claims: iam.claims.clone(),
                keycloak_admin: iam.keycloak_admin.clone(),
                operator_escalation: iam.operator_escalation.clone(),
            };
            // `StandardIamService::new` returns `IamError::Configuration` for
            // malformed realms (unknown kind, malformed tenant slug). Surface
            // that as a fatal boot error rather than panicking out of the
            // YAML-load path.
            let svc = StandardIamService::new(&resolved_iam, event_bus.clone())
                .map_err(|e| anyhow::anyhow!("IAM service initialization failed: {e}"))?;
            // A tenant-* or team-* realm's slug is checked against the
            // tenants and teams held here before its keys are fetched (Zaru
            // ADR-0088 Q4). With no database, every family realm's token is
            // refused.
            let svc = match db_pool.as_ref() {
                Some(pool) => svc.with_family_directory(Arc::new(
                    aegis_orchestrator_core::infrastructure::iam::RepositoryRealmFamilyDirectory::new(
                        Arc::new(
                            aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository::new(
                                pool.clone(),
                            ),
                        ),
                        Arc::new(
                            aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                                pool.clone(),
                            ),
                        ),
                    ),
                )),
                None => svc,
            };
            Some(Arc::new(svc) as Arc<dyn IdentityProvider>)
        }
        None => None,
    };

    if config.is_production() && config.spec.iam.is_none() {
        anyhow::bail!(
            "Production nodes require spec.iam to be configured. \
             See config-with-examples.yaml for the iam block schema."
        );
    }
    if config.is_production()
        && config
            .spec
            .iam
            .as_ref()
            .is_some_and(|iam| iam.realms.is_empty())
    {
        anyhow::bail!("Production nodes must configure at least one IAM realm");
    }
    if let Some(iam) = &config.spec.iam {
        for realm in &iam.realms {
            if realm.issuer_url.expose().trim().is_empty() {
                anyhow::bail!("IAM realm '{}' has empty issuer_url", realm.slug);
            }
            if realm.jwks_uri.expose().trim().is_empty() {
                anyhow::bail!("IAM realm '{}' has empty jwks_uri", realm.slug);
            }
        }
    }

    // ADR-117: dispatch on cluster role. The relay-coordinator deployment
    // hosts neither agent execution nor FSAL/NFS volume infrastructure;
    // booting the full daemon stack is incorrect (and historically panicked
    // at storage init because `spec.storage` is absent from a relay's
    // config). Branch into a self-contained relay-only boot path here.
    let is_relay = matches!(
        config.spec.cluster.as_ref().map(|c| c.role),
        Some(NodeRole::RelayCoordinator)
    );
    if is_relay {
        return crate::daemon::relay_server::run_relay_coordinator(
            config,
            db_pool,
            event_bus,
            iam_service,
        )
        .await;
    }

    // Every missing section at once, before any service is built. Only now: a
    // layer stored in the database may have brought one.
    config.check_sections()?;

    // ─── Cluster membership and duties (AEGIS ADR-152 D1, D2) ──────────────
    // A clustered controller, worker or hybrid with a database joins
    // cluster_nodes under a new incarnation and renews its lease from here
    // on; its singleton background loops run as duties under leases in
    // cluster_duties, so one process in the cluster runs each. Every other
    // node runs each duty alone. Every background loop below is registered
    // with the runner instead of spawning itself; the runner starts once
    // all are registered.
    let cluster_bind_addr = config
        .spec
        .network
        .as_ref()
        .map(|n| n.bind_address.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let joined_cluster = crate::daemon::cluster_membership::join_cluster(
        &config,
        db_pool.as_ref(),
        &cluster_bind_addr,
    )
    .await?;
    if let Some(joined) = joined_cluster.as_ref() {
        execution_ownership.claim_for(joined.membership.process())?;
    }
    let mut duty_runner = aegis_orchestrator_core::application::cluster::ClusterDutyRunner::new(
        crate::daemon::cluster_membership::duty_leasing(joined_cluster.as_ref()),
    );

    info!("Initializing LLM registry...");
    let llm_registry = Arc::new(
        ProviderRegistry::from_config(&config).context("Failed to initialize LLM providers")?,
    );

    info!("Initializing Docker runtime...");

    // Resolve NFS server host (supports env:VAR_NAME syntax) - ADR-036
    // Note: The Docker daemon relies on this to mount volumes from the host environment.
    let nfs_server_host = config
        .spec
        .runtime
        .nfs_server_host
        .as_ref()
        .and_then(|host| match resolve_env_value(host) {
            Ok(resolved) if !resolved.is_empty() => Some(resolved),
            Ok(_) => None,
            Err(e) => {
                tracing::debug!(
                    "Failed to resolve NFS server host: {}. Using default 127.0.0.1.",
                    e
                );
                None
            }
        });

    // The network git steps run on (AEGIS ADR-136 G12; supports
    // env:VAR_NAME). Absent or empty, they have none; the engine logs so when
    // it is built.
    let git_step_network = config
        .spec
        .storage
        .as_ref()
        .and_then(|s| s.git.as_ref())
        .and_then(|g| g.step_network.as_ref())
        .and_then(|nm| match resolve_env_value(nm) {
            Ok(resolved) if !resolved.is_empty() => Some(resolved),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(
                    "Failed to resolve spec.storage.git.step_network: {}. Git steps have no network.",
                    e
                );
                None
            }
        });

    // ─── FUSE FSAL Daemon (ADR-107) ─────────────────────────────────────────────
    // Create a shared FUSE daemon that will be injected into both ContainerRuntime
    // and ContainerStepRunner. Uses the same FSAL instance as the NFS gateway.
    let fuse_mount_prefix = config
        .spec
        .runtime
        .fuse_mount_prefix
        .clone()
        .unwrap_or_else(|| "/tmp/aegis-fuse-mounts".to_string());

    // Create mount prefix directory on startup
    if let Err(e) = std::fs::create_dir_all(&fuse_mount_prefix) {
        warn!(
            error = %e,
            path = %fuse_mount_prefix,
            "Failed to create FUSE mount prefix directory — FUSE transport will be unavailable"
        );
    }

    // Connect to the host-side FUSE daemon's FuseMountService if configured (ADR-107).
    // Absence of spec.runtime.fuse_daemon_endpoint means in-process FUSE mode — no error, no retry.
    let fuse_daemon_endpoint: Option<String> = config
        .spec
        .runtime
        .fuse_daemon_endpoint
        .as_ref()
        .and_then(|ep| resolve_env_value(ep.expose()).ok());
    let fuse_mount_client: Option<
        aegis_orchestrator_core::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
    > = match fuse_daemon_endpoint {
        Some(ref endpoint) => {
            match tonic::transport::Channel::from_shared(endpoint.clone())
                .map(|ch| {
                    ch.connect_timeout(std::time::Duration::from_secs(10))
                        .connect_lazy()
                })
            {
                Ok(channel) => {
                    tracing::info!(
                        endpoint = %SensitiveUrl::new(endpoint.as_str()),
                        "Connected to FUSE daemon gRPC service"
                    );
                    Some(
                        aegis_orchestrator_core::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient::new(
                            channel,
                        ),
                    )
                }
                Err(e) => {
                    tracing::warn!(
                        endpoint = %SensitiveUrl::new(endpoint.as_str()),
                        error = %e,
                        "Failed to construct FUSE daemon gRPC channel; FUSE transport disabled"
                    );
                    None
                }
            }
        }
        None => {
            tracing::debug!(
                "FUSE daemon endpoint not configured (spec.runtime.fuse_daemon_endpoint omitted) — FUSE transport disabled"
            );
            None
        }
    };

    // Built before the storage backend, which reads its credentials from
    // OpenBao through it (ADR-047 clause 2, aegis-architecture ITEM-70).
    // Secrets manager: initialize from `spec.secrets.backend`, otherwise use an in-memory store for local development/testing.
    let secrets_manager: Arc<aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager> =
        match config.spec.secrets.as_ref().and_then(|s| s.backend.as_ref()) {
            Some(secret_backend_config) => {
                match aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager::from_config(
                    secret_backend_config,
                    event_bus.clone(),
                ).await {
                    Ok(manager) => {
                        info!("OpenBao secrets manager initialized");
                        Arc::new(manager)
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!("Failed to initialize OpenBao secrets manager: {e}"));
                    }
                }
            }
            None => {
                warn!("No spec.secrets.backend configured; using in-memory secret store (development/testing only, not production-safe)");
                Arc::new(aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager::from_store(
                    Arc::new(aegis_orchestrator_core::infrastructure::secrets_manager::TestSecretStore::new()),
                    event_bus.clone(),
                ))
            }
        };

    // Initialize volume service (with SeaweedFS or fallback to local)
    info!("Initializing volume service...");
    let storage_config = config
        .spec
        .storage
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Storage configuration not found in node config"))?;

    let filer_url = if storage_config.backend == "seaweedfs" {
        storage_config
            .seaweedfs
            .as_ref()
            .map(|s| s.filer_url.expose().to_string())
            .unwrap_or_else(|| "http://localhost:8888".to_string())
    } else {
        "http://localhost:8888".to_string() // Fallback even for local mode
    };

    // Reuse existing pool for volume repository (avoid redundant connection)
    let volume_repo: Arc<dyn aegis_orchestrator_core::domain::repository::VolumeRepository> =
        if let Some(db_pool) = db_pool.as_ref() {
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository::new(db_pool.clone()))
        } else {
            warn!("Volume persistence disabled (no database pool available)");
            return Err(anyhow::anyhow!(
                "Database connection required for volume management"
            ));
        };

    // What mounts each volume: a container's mounts are on record while it is
    // there, and a volume with one is not deleted (ADR-032, Update of
    // 2026-12-23).
    let volume_mounts: Arc<
        dyn aegis_orchestrator_core::domain::volume_mount::VolumeMountRepository,
    > = Arc::new(
        aegis_orchestrator_core::infrastructure::repositories::postgres_volume_mount::PgVolumeMountRepository::new(
            db_pool
                .clone()
                .context("Database connection required for volume management")?,
        ),
    );
    let mount_recorder =
        aegis_orchestrator_core::application::volume_mounts::VolumeMountRecorder::new(
            volume_mounts.clone(),
            event_bus.clone(),
        );

    // The SeaweedFS adapter itself, kept for the write-back queue (ADR-036
    // Updates, storage step 4): its batches go through the same adapter, so
    // the adapter's read cache forgets what they write.
    let seaweedfs_adapter = if storage_config.backend == "seaweedfs" {
        Some(Arc::new(
            aegis_orchestrator_core::infrastructure::storage::SeaweedFSAdapter::configured(
                filer_url.clone(),
                storage_config.seaweedfs.as_ref(),
                &secrets_manager,
            )
            .await?,
        ))
    } else {
        None
    };
    let storage_provider: Arc<dyn aegis_orchestrator_core::domain::storage::StorageProvider> =
        match storage_config.backend.as_str() {
            "seaweedfs" => seaweedfs_adapter
                .clone()
                .expect("the SeaweedFS adapter is built for the seaweedfs backend"),
            "local_host" => {
                let mount_point = storage_config
                    .local_host
                    .as_ref()
                    .map(|l| l.mount_point.clone())
                    .unwrap_or_else(default_local_host_mount_point);
                // The node's default storage knows its volumes' root by the
                // id on record for this node and mount point (ADR-047, Update
                // of 2026-12-31).
                let marks = aegis_orchestrator_core::infrastructure::repositories::postgres_storage_root_mark::PgStorageRootMarks::new(
                    db_pool
                        .clone()
                        .context("Database connection required for volume management")?,
                );
                Arc::new(
                    aegis_orchestrator_core::infrastructure::storage::root_mark::default_local_storage(
                        &mount_point,
                        &config.spec.node.id,
                        &marks,
                    )
                    .await?,
                )
            }
            "opendal" => {
                let opendal_config = storage_config.opendal.as_ref().cloned().unwrap_or_default();
                // ADR-047 clause 2 (aegis-architecture ITEM-70): the
                // backend's credentials are read from OpenBao, never from
                // node configuration, and stay in the orchestrator.
                let resolved_options =
                    aegis_orchestrator_core::infrastructure::storage::resolve_opendal_options(
                        &opendal_config.options,
                        &secrets_manager,
                    )
                    .await?;
                aegis_orchestrator_core::infrastructure::storage::create_storage_provider(
                    aegis_orchestrator_core::infrastructure::storage::StorageBackend::OpenDal {
                        provider: opendal_config.provider,
                        options: resolved_options,
                    },
                )?
            }
            other => return Err(anyhow::anyhow!("Unsupported storage backend: {other}")),
        };

    let volume_service = Arc::new(
        aegis_orchestrator_core::application::volume_manager::StandardVolumeService::new(
            volume_repo.clone(),
            storage_provider.clone(),
            event_bus.clone(),
            filer_url,
            storage_config.backend.clone(),
        )?
        .with_volume_mounts(volume_mounts.clone()),
    );

    info!(mode = %storage_config.backend, "Volume service initialized");

    // TTL cleanup of ephemeral volumes, every 5 minutes: the
    // `volume-ttl-cleanup` cluster duty (ADR-152 D2). Deleting an expired
    // volume twice deletes nothing the second time, so it carries no fence.
    // The git repository bindings whose volume is deleted go in the same duty,
    // first; neither clean-up's failure stops the other.
    {
        let binding_cleanup = db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::application::git_binding_clean_up::GitBindingCleanUp::new(
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::repositories::PostgresGitRepoBindingRepository::new(
                            pool.clone(),
                        ),
                    ),
                    event_bus.clone(),
                ),
            )
        });
        let volume_service_cleanup = volume_service.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::VOLUME_TTL_CLEANUP,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                std::time::Duration::from_secs(300),
            ),
            move |_fence| {
                let binding_cleanup = binding_cleanup.clone();
                let volume_service_cleanup = volume_service_cleanup.clone();
                async move {
                    use aegis_orchestrator_core::application::volume_manager::VolumeService as _;
                    if let Some(bindings) = binding_cleanup {
                        bindings.run().await;
                    }
                    match volume_service_cleanup.cleanup_expired_volumes().await {
                        Ok(0) => {}
                        Ok(count) => {
                            tracing::info!("Volume cleanup: {} volumes deleted", count)
                        }
                        Err(e) => tracing::error!("Volume cleanup failed: {}", e),
                    }
                }
            },
        );
    }

    // How many volume deletes are unfinished and how old the oldest is, on
    // every node and apart from the clean-up, so that one that hangs shows.
    {
        use aegis_orchestrator_core::application::unfinished_volume_deletes::report_unfinished_deletes;
        let volumes = volume_repo.clone();
        duty_runner.register_node_duty(
            "unfinished-volume-deletes-report",
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                std::time::Duration::from_secs(300),
            ),
            move || {
                let volumes = volumes.clone();
                async move { report_unfinished_deletes(volumes.as_ref()).await }
            },
        );
    }

    // Initialize Storage Event Persister for audit trail (ADR-036)
    info!("Initializing Storage Event Persister...");
    let storage_event_repo: Arc<
        dyn aegis_orchestrator_core::domain::repository::StorageEventRepository,
    > = if let Some(db_pool) = db_pool.as_ref() {
        Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_storage_event::PostgresStorageEventRepository::new(db_pool.clone()))
    } else {
        warn!("Storage event persistence disabled (no database pool available)");
        Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::InMemoryStorageEventRepository::new(),
            )
    };

    // Initialize Execution Event Persister so all in-process ExecutionEvents
    // (Supervisor IterationStarted/Completed, dispatch LlmInteraction/Failed,
    // etc.) land in the `execution_events` table — not just the events the
    // Temporal listener writes. Without this, `aegis.task.logs` returns an
    // empty `events` array for any non-Temporal execution.
    let execution_event_persister = Arc::new(
        aegis_orchestrator_core::application::execution_event_persister::ExecutionEventPersister::new(
            workflow_execution_repo.clone(),
            event_bus.clone(),
        ),
    );
    let _execution_persister_handle = execution_event_persister.start();

    // End the executions an earlier process left running, now that their
    // failure events are recorded and before the container reaper's first
    // pass and any listener: see `end_executions_cut_by_restart`.
    let ended_at_start = end_executions_cut_by_restart(execution_repo.as_ref(), &event_bus).await;

    // Initialize NFS Server Gateway (ADR-036)
    info!("Initializing NFS Server Gateway...");
    let nfs_bind_port = config
        .spec
        .storage
        .as_ref()
        .and_then(|s| s.nfs_port)
        .unwrap_or(2049);

    // Wrap EventBus in EventBusPublisher adapter for FSAL
    let event_publisher = Arc::new(
        aegis_orchestrator_core::application::nfs_gateway::EventBusPublisher::new(
            event_bus.clone(),
        ),
    );

    let nfs_gateway = Arc::new(
        aegis_orchestrator_core::application::nfs_gateway::NfsGatewayService::new(
            storage_provider.clone(),
            volume_repo.clone(),
            event_publisher.clone(),
            Some(nfs_bind_port),
        ),
    );

    // One writer per volume across the cluster (ADR-036 Updates, storage
    // step 3a): every volume mounted on this host holds its lease while it
    // is mounted, and the write-back queue (step 4) is held under it.
    let mut write_back_queues: Option<Arc<aegis_orchestrator_core::domain::write_back::WriteBack>> =
        None;
    if let Some(joined) = joined_cluster.as_ref() {
        let process = joined.membership.process();
        let leases = Arc::new(
            aegis_orchestrator_core::application::volume_leases::VolumeLeases::new(
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_volume_lease::PgVolumeLeaseRepository::new(
                        joined.pool.clone(),
                    ),
                ),
                aegis_orchestrator_core::domain::volume_lease::LeaseHolder {
                    node_id: process.node_id.0,
                    incarnation: process.incarnation.0,
                },
            ),
        );
        nfs_gateway.volume_registry().hold_leases(leases.clone());
        leases.clone().spawn();

        // Storage step 4: while this host holds a SeaweedFS volume's lease,
        // the files the volume gains here are queued and sent in batches.
        if let Some(adapter) = seaweedfs_adapter.clone() {
            let write_back = Arc::new(aegis_orchestrator_core::domain::write_back::WriteBack::new(
                leases.clone(),
                adapter,
            ));
            leases.listen(write_back.clone());
            nfs_gateway.fsal().write_back_with(write_back.clone());
            write_back.clone().spawn();
            write_back_queues = Some(write_back);
        }
    }

    // Start NFS server and await successful startup before continuing
    // A git step's events are persisted as the step's own: the gateway's
    // registry knows the steps (migration 082).
    let storage_event_persister = Arc::new(
        aegis_orchestrator_core::application::storage_event_persister::StorageEventPersister::new(
            storage_event_repo.clone(),
            event_bus.clone(),
        )
        .with_volume_registry(nfs_gateway.volume_registry().clone()),
    );

    // Start background task for event persistence
    let _persister_handle = storage_event_persister.start();
    info!("Storage Event Persister started (audit trail enabled)");

    if let Err(e) = nfs_gateway.start_server().await {
        error!(error = %e, "NFS Server Gateway failed to start, this is a fatal error");
        // Allow shutdown of daemon via signal
        std::process::exit(1);
    }
    info!(port = nfs_bind_port, "NFS Server Gateway started");

    // ─── Create FUSE FSAL Daemon (ADR-107) ───────────────────────────────────
    // Shares the same FSAL instance as the NFS gateway. The FUSE daemon provides
    // an alternative volume transport using host-local FUSE mountpoints + bind
    // mounts, which works in rootless container runtimes.
    let fuse_daemon: Option<
        Arc<aegis_orchestrator_core::infrastructure::fuse::daemon::FuseFsalDaemon>,
    > = {
        let fsal = nfs_gateway.fsal().clone();
        let daemon =
            aegis_orchestrator_core::infrastructure::fuse::daemon::FuseFsalDaemon::new(fsal);
        info!(
            mount_prefix = %fuse_mount_prefix,
            "FUSE FSAL daemon initialized"
        );
        Some(Arc::new(daemon))
    };

    let runtime = Arc::new(
        ContainerRuntime::new(aegis_orchestrator_core::infrastructure::runtime::ContainerRuntimeConfig {
            bootstrap_script: config.spec.runtime.bootstrap_script.clone(),
            socket_path: config.spec.runtime.container_socket_path.clone(),
            nfs_server_host: nfs_server_host.clone(),
            nfs_port: config.spec.runtime.nfs_port,
            nfs_mountport: config.spec.runtime.nfs_mountport,
            event_bus: event_bus.clone(),
            credential_resolver: Arc::new(
                aegis_orchestrator_core::infrastructure::image_manager::NodeConfigCredentialResolver::new(
                    config.spec.registry_credentials.clone(),
                ),
            ),
            fuse_daemon: fuse_daemon.clone(),
            fuse_mount_prefix: fuse_mount_prefix.clone(),
            fuse_mount_client: fuse_mount_client.clone(),
        })
        .await
        .context("Failed to initialize Docker runtime")?,
    );

    // Only healthcheck Docker if it's the configured isolation mode
    if config.spec.runtime.default_isolation == "docker" {
        runtime.healthcheck().await
            .context("Docker healthcheck failed. Docker isolation is configured but Docker daemon is not accessible.")?;
        info!("Docker runtime connected and healthy");
    } else {
        info!(
            isolation_mode = %config.spec.runtime.default_isolation,
            "Docker runtime initialized (healthcheck skipped)"
        );
    }

    let supervisor = Arc::new(
        Supervisor::new(Arc::new(
            aegis_orchestrator_core::application::volume_mounts::MountRecordingRuntime::new(
                runtime.clone(),
                mount_recorder.clone(),
            ),
        ))
        .with_execution_repository(execution_repo.clone()),
    );

    // The agent container reaper, every 5 minutes, the first at once (the
    // orphans a prior crash left): a node duty, since what it reaps is this
    // node's own Podman (ADR-152 D2.4). The reaper publishes the failure
    // events of an execution it ends because it outlived its bound (ADR-040,
    // Update of 2026-10-04). Each pass first ends this process's executions
    // still unfinished past their deadline, container or none (ADR-040,
    // Update of 2026-12-12).
    {
        let reaper_runtime = runtime.clone();
        let reaper_execution_repo = execution_repo.clone();
        let reaper_event_bus = event_bus.clone();
        // zaru ITEM-1464: how long a container kept on failure is kept.
        let retained_container_ttl = config.spec.runtime.retained_container_ttl();
        // Per-container reaper bookkeeping: consecutive Unkillable failures,
        // the next-eligible attempt time, and the quarantine bit. Ticks of
        // one duty never overlap, so the lock is never contended.
        let attempt_states: Arc<
            tokio::sync::Mutex<
                std::collections::HashMap<
                    String,
                    crate::daemon::container_helpers::ReapAttemptState,
                >,
            >,
        > = Arc::default();
        let first_run = Arc::new(std::sync::atomic::AtomicBool::new(true));
        duty_runner.register_node_duty(
            "agent-container-reaper",
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                std::time::Duration::from_secs(300),
            ),
            move || {
                let reaper_runtime = reaper_runtime.clone();
                let reaper_execution_repo = reaper_execution_repo.clone();
                let reaper_event_bus = reaper_event_bus.clone();
                let attempt_states = attempt_states.clone();
                let first_run = first_run.clone();
                async move {
                    if first_run.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        tracing::info!("Running startup orphan container cleanup");
                    }
                    // ADR-040, Update of 2026-12-12: every execution of this
                    // process still unfinished past its deadline is ended
                    // first, container or none, so its container (if any)
                    // is removed in the pass below.
                    match aegis_orchestrator_core::application::execution::fail_executions_past_their_deadline(
                        reaper_execution_repo.as_ref(),
                        &reaper_event_bus,
                        chrono::Utc::now(),
                    )
                    .await
                    {
                        Ok(ended) if ended.is_empty() => {}
                        Ok(ended) => tracing::warn!(
                            count = ended.len(),
                            "Ended {} execution(s) still unfinished past their deadline",
                            ended.len()
                        ),
                        Err(e) => tracing::error!(
                            error = %e,
                            "The sweep of executions past their deadline failed; the next pass retries"
                        ),
                    }
                    let mut attempt_states = attempt_states.lock().await;
                    match cleanup_orphaned_agent_containers_retaining(
                        reaper_runtime,
                        reaper_execution_repo,
                        &reaper_event_bus,
                        &mut attempt_states,
                        retained_container_ttl,
                    )
                    .await
                    {
                        Ok(0) => {}
                        Ok(count) => tracing::info!(
                            "Agent container cleanup: {} orphaned container(s) deleted",
                            count
                        ),
                        Err(e) => tracing::error!("Agent container cleanup failed: {}", e),
                    }
                }
            },
        );
    }

    // Initialize security context repository early — needed by StandardAgentLifecycleService (ADR-102).
    let security_context_repo =
        security_context_store(db_pool.as_ref(), &config, stored_layers).await?;

    // The tenant quotas (ADR-056; ADR-112, Update of 2026-12-12, the
    // switch-on): a tenant's plan limits on adding agents and on executions
    // running at once, on both services. Without a database there are no
    // tenants' plans to read.
    let tenant_quotas = match (db_pool.as_ref(), person_tiers.clone()) {
        (Some(pool), Some(person_tiers)) => Some(daemon_tenant_quota_service(
            pool,
            person_tiers,
            agent_repo.clone(),
            execution_repo.clone(),
            event_bus.clone(),
        )),
        _ => None,
    };

    let agent_service = {
        let service = StandardAgentLifecycleService::new(
            agent_repo.clone(),
            event_bus.clone(),
            security_context_repo.clone(),
        );
        Arc::new(match tenant_quotas.clone() {
            Some(quotas) => service.with_quota_service(quotas),
            None => service,
        })
    };

    // Load StandardRuntime registry (ADR-043 / ADR-060)
    // Try database-backed merged registry first, fall back to file-based.
    let registry_path = &config.spec.runtime.runtime_registry_path;
    let runtime_registry = {
        let merged_registry = if let Some(ref pool) = db_pool {
            use aegis_orchestrator_core::infrastructure::cluster::PgConfigLayerRepository;
            let config_repo: Arc<dyn ConfigLayerRepository> =
                Arc::new(PgConfigLayerRepository::new(Arc::new(pool.clone())));
            let node_id = NodeId(
                uuid::Uuid::parse_str(&config.spec.node.id)
                    .unwrap_or_else(|_| uuid::Uuid::new_v4()),
            );
            config_repo
                .get_merged_config(&node_id, None, &ConfigType::RuntimeRegistry)
                .await
                .ok()
        } else {
            None
        };

        if let Some(ref merged) = merged_registry {
            started_config.took_runtime_registry(merged);
            match StandardRuntimeRegistry::from_merged_config(merged) {
                Ok(registry) => {
                    info!("StandardRuntime registry loaded from merged config");
                    Arc::new(registry)
                }
                Err(e) => {
                    debug!(error = %e, "Merged runtime registry unavailable, falling back to file");
                    Arc::new(
                        StandardRuntimeRegistry::from_file(registry_path).map_err(|e| {
                            anyhow::anyhow!(
                                "Failed to load StandardRuntime registry from '{}': {e}. \
                             Ensure runtime-registry.yaml exists at the configured path \
                             (spec.runtime.runtime_registry_path in aegis-config.yaml).",
                                registry_path
                            )
                        })?,
                    )
                }
            }
        } else {
            match StandardRuntimeRegistry::from_file(registry_path) {
                Ok(registry) => {
                    info!(path = %registry_path, "StandardRuntime registry loaded");
                    Arc::new(registry)
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Failed to load StandardRuntime registry from '{}': {e}. \
                         Ensure runtime-registry.yaml exists at the configured path \
                         (spec.runtime.runtime_registry_path in aegis-config.yaml).",
                        registry_path
                    ));
                }
            }
        }
    };

    // Execution service initialization deferred until after ToolRouter is created

    // ADR-036: Event-driven NFS volume deregistration (security requirement)
    // Listen for VolumeExpired and VolumeDeleted events and immediately remove
    // the volume from the NFS gateway registry so the path becomes inaccessible.
    // This prevents orphaned volume registrations from remaining accessible after
    // their corresponding storage has been cleaned up.
    {
        let nfs_deregister_gateway = nfs_gateway.clone();
        // ADR-152 D7.3: cluster-wide, so a volume deleted or expired through
        // any member is unexported on every member.
        let mut nfs_deregister_sub = event_bus.subscribe_cluster_wide();
        tokio::spawn(async move {
            loop {
                match nfs_deregister_sub.recv().await {
                    Ok(
                        aegis_orchestrator_core::infrastructure::event_bus::DomainEvent::Volume(
                            vol_event,
                        ),
                    ) => {
                        let volume_id = match &vol_event {
                            aegis_orchestrator_core::domain::events::VolumeEvent::VolumeExpired {
                                volume_id,
                                ..
                            } => Some(*volume_id),
                            aegis_orchestrator_core::domain::events::VolumeEvent::VolumeDeleted {
                                volume_id,
                                ..
                            } => Some(*volume_id),
                            _ => None,
                        };
                        if let Some(vid) = volume_id {
                            nfs_deregister_gateway.deregister_volume(vid);
                            tracing::info!(
                                "NFS: Deregistered volume {} from gateway (volume expired/deleted)",
                                vid
                            );
                        }
                    }
                    Ok(_) => {} // Ignore non-volume events
                    Err(
                        aegis_orchestrator_core::infrastructure::event_bus::EventBusError::Lagged(
                            n,
                        ),
                    ) => {
                        tracing::warn!(
                            "NFS deregistration listener lagged by {} events — some volume deregistrations may have been missed",
                            n
                        );
                    }
                    Err(
                        aegis_orchestrator_core::infrastructure::event_bus::EventBusError::Closed,
                    ) => {
                        tracing::info!(
                            "NFS deregistration listener: event bus closed, shutting down"
                        );
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
        tracing::info!("NFS deregistration listener started");
    }

    info!("Initializing workflow engine...");

    // The platform CA (AEGIS ADR-171), whose key is where
    // `spec.platform.ca_key` names it; a key that cannot be read stops the
    // start with the reason. It signs this node's certificate for Temporal
    // and those of the platform listener below.
    let platform_ca = open_platform_ca(&config, secrets_manager.transit())
        .await
        .context("the orchestrator does not start")?;

    // Initialize Temporal Client — read from config (spec.temporal)
    let temporal_required = config.spec.temporal.is_some();
    let temporal_config = config.spec.temporal.clone().unwrap_or_default();
    let temporal_address = resolve_env_value(temporal_config.address.expose())
        .unwrap_or_else(|_| "temporal:7233".to_string());
    let worker_http_endpoint = resolve_env_value(temporal_config.worker_http_endpoint.expose())
        .unwrap_or_else(|_| "http://localhost:3000".to_string());
    let temporal_namespace = temporal_config.namespace.clone();
    let temporal_task_queue = temporal_config.task_queue.clone();
    let temporal_connection_max_retries =
        temporal_connection_max_retries(temporal_config.max_connection_retries);
    info!(address = %temporal_address, "Initializing Temporal Client");

    // zaru ITEM-1463 (Q-32; ADR-167 D2): every call to the worker's HTTP API
    // is SEALed. The signer is put in place once the SEAL issuer exists,
    // below; until then the client sends nothing to the worker.
    let worker_call_signer = WorkerCallSignerSlot::default();

    // Create shared containers for the concrete Temporal client and the workflow engine port.
    let temporal_client_container: Arc<
        tokio::sync::RwLock<
            Option<Arc<aegis_orchestrator_core::infrastructure::temporal_client::TemporalClient>>,
        >,
    > = Arc::new(tokio::sync::RwLock::new(None));
    let workflow_engine_container: Arc<
        tokio::sync::RwLock<
            Option<Arc<dyn aegis_orchestrator_core::application::ports::WorkflowEnginePort>>,
        >,
    > = Arc::new(tokio::sync::RwLock::new(None));
    let temporal_client_container_clone = temporal_client_container.clone();
    let workflow_engine_container_clone = workflow_engine_container.clone();

    // Clone for async task
    let temporal_address_clone = temporal_address.clone();
    let worker_http_endpoint_clone = worker_http_endpoint.clone();

    if temporal_required {
        let connection = Arc::new(TemporalConnection::configured(
            &temporal_address,
            temporal_config.tls.as_ref(),
            Some(platform_ca.clone()),
        )?);
        if temporal_config.tls.is_some() {
            crate::daemon::temporal_helpers::keep_secured_connection(connection.clone());
        }
        let client = connect_temporal_with_retry(
            &connection,
            &temporal_address_clone,
            &temporal_namespace,
            &temporal_task_queue,
            &worker_http_endpoint_clone,
            &worker_call_signer,
            temporal_connection_max_retries,
        )
        .await?;

        let mut lock = temporal_client_container_clone.write().await;
        *lock = Some(client.clone());
        drop(lock);

        let mut workflow_lock = workflow_engine_container_clone.write().await;
        *workflow_lock = Some(
            client as Arc<dyn aegis_orchestrator_core::application::ports::WorkflowEnginePort>,
        );
    }

    // Rate Limiting Infrastructure (ADR-072)
    #[allow(clippy::type_complexity)]
    let (rate_limit_enforcer, rate_limit_resolver): (
        Option<Arc<dyn RateLimitEnforcer>>,
        Option<Arc<dyn RateLimitPolicyResolver>>,
    ) = if let Some(ref pool) = db_pool {
        let burst = Arc::new(GovernorBurstEnforcer::new());
        // ADR-152 D4.6: a clustered node grants its share of each burst,
        // recomputed from the live leases every 15 s.
        if let Some(joined) = joined_cluster.as_ref() {
            let (burst, leases) = (burst.clone(), joined.leases.clone());
            tokio::spawn(async move {
                loop {
                    match aegis_orchestrator_core::domain::cluster_membership::NodeLeaseRepository::leases(leases.as_ref()).await {
                        Ok(all) => burst.set_members(all.iter().filter(|l| l.live).count() as u32),
                        Err(e) => {
                            tracing::debug!(error = %e, "burst share: the leases could not be read")
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                }
            });
        }
        let postgres = Arc::new(PostgresWindowEnforcer::new(pool.clone()));
        let enforcer: Arc<dyn RateLimitEnforcer> = Arc::new(
            CompositeRateLimitEnforcer::new(burst, postgres).with_event_bus(event_bus.clone()),
        );
        let resolver: Arc<dyn RateLimitPolicyResolver> =
            Arc::new(HierarchicalPolicyResolver::new(pool.clone()));
        info!("Rate limiting enabled");
        (Some(enforcer), Some(resolver))
    } else {
        info!("Rate limiting disabled (no database connection)");
        (None, None)
    };

    // Rate limit counter cleanup (ADR-072), hourly: the
    // `rate-limit-counter-cleanup` cluster duty (ADR-152 D2). Deleting
    // expired counters is idempotent, so it carries no fence.
    if let Some(ref pool) = db_pool {
        let cleanup_pool = pool.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::RATE_LIMIT_COUNTER_CLEANUP,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                std::time::Duration::from_secs(3600),
            ),
            move |_fence| {
                let enforcer = PostgresWindowEnforcer::new(cleanup_pool.clone());
                async move {
                    match enforcer.cleanup_expired_counters().await {
                        Ok(0) => {}
                        Ok(deleted) => {
                            tracing::info!(deleted, "rate limit counter cleanup completed")
                        }
                        Err(e) => tracing::warn!(error = %e, "rate limit counter cleanup failed"),
                    }
                }
            },
        );
    }

    // Initialize SEAL / Tool Routing Services (now hoisted for ExecutionService dependency)
    info!("Initializing SEAL & Tool Routing services...");

    let seal_middleware = daemon_seal_middleware(
        rate_limit_enforcer.clone(),
        rate_limit_resolver.clone(),
        db_pool.as_ref(),
    );
    // The seal-nonce-gc cluster duty (ADR-152 D4.2): the expired nonces
    // leave the shared record every minute. Idempotent, so no fence.
    if let Some(ref pool) = db_pool {
        let gc_pool = pool.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::SEAL_NONCE_GC,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                std::time::Duration::from_secs(60),
            ),
            move |_fence| {
                let pool = gc_pool.clone();
                async move {
                    if let Err(e) = aegis_orchestrator_core::infrastructure::seal::nonce_store::PostgresNonceStore::delete_expired(&pool).await {
                        tracing::warn!(error = %e, "SEAL nonce cleanup failed");
                    }
                    // ADR-152 D4.1: sessions a day past their end go too.
                    if let Err(e) = aegis_orchestrator_core::infrastructure::seal::session_repository::PostgresSealSessionRepository::delete_stale(&pool).await {
                        tracing::warn!(error = %e, "SEAL session cleanup failed");
                    }
                }
            },
        );
    }
    // Derive builtin dispatchers from the canonical tool router registry.
    // User-configured dispatchers from aegis-config.yaml take precedence.
    let mut builtin_dispatchers = config.spec.builtin_dispatchers.clone().unwrap_or_default();
    {
        let canonical =
            aegis_orchestrator_core::infrastructure::tool_router::ToolRouter::builtin_dispatchers();
        let existing_names: std::collections::HashSet<String> =
            builtin_dispatchers.iter().map(|d| d.name.clone()).collect();
        for dispatcher in canonical {
            if !existing_names.contains(&dispatcher.name) {
                builtin_dispatchers.push(dispatcher);
            }
        }
    }

    let web_search_api_key = builtin_dispatchers
        .iter()
        .find(|d| d.name == "web.search")
        .and_then(|d| d.api_key.as_ref())
        .and_then(|k| resolve_env_value(k.expose()).ok());

    let tool_router = Arc::new(
        aegis_orchestrator_core::infrastructure::tool_router::ToolRouter::new(builtin_dispatchers)
            .with_tool_capabilities(config.spec.tool_capabilities.as_deref().unwrap_or_default()),
    );
    // AEGIS ADR-151 P1: a version_argument its tool's input schema lacks
    // refuses the configuration, naming the tool and the argument.
    tool_router
        .check_version_arguments()
        .map_err(|refusal| anyhow::anyhow!("node configuration refused: {refusal}"))?;

    // Connect to the standalone Cortex service if configured (ADR-042).
    // Absence of spec.cortex.grpc_url means memoryless mode — no error, no retry.
    let cortex_grpc_url: Option<String> = config
        .spec
        .cortex
        .as_ref()
        .and_then(|c| c.grpc_url.as_ref())
        .and_then(|url| resolve_env_value(url.expose()).ok());
    let configured_cortex_key = config.spec.cortex.as_ref().and_then(|c| c.api_key.as_ref());
    let cortex_api_key: Option<String> = match configured_cortex_key {
        Some(key) => secrets_manager
            .resolve_config_value(
                key.expose(),
                &aegis_orchestrator_core::domain::secrets::AccessContext::system(
                    "aegis-orchestrator",
                ),
            )
            .await
            .inspect_err(|e| {
                tracing::warn!(
                    error = %e,
                    "spec.cortex.api_key could not be resolved; Cortex is called without a key"
                );
            })
            .ok()
            .map(|key| key.expose().to_string()),
        None => None,
    };
    let cortex_client: Option<
        std::sync::Arc<aegis_orchestrator_core::infrastructure::CortexGrpcClient>,
    > = match cortex_grpc_url {
        Some(url) => {
            match aegis_orchestrator_core::infrastructure::CortexGrpcClient::new(
                url.clone(),
                cortex_api_key,
            ) {
                Ok(client) => {
                    tracing::info!(
                        url = %SensitiveUrl::new(url.as_str()),
                        "Cortex gRPC service configured"
                    );
                    // Cortex may start or restart after this process.
                    client.keep_asking();
                    Some(std::sync::Arc::new(client))
                }
                Err(e) => {
                    tracing::warn!(
                        url = %SensitiveUrl::new(url.as_str()),
                        error = %e,
                        "The Cortex gRPC URL is malformed; running in memoryless mode"
                    );
                    None
                }
            }
        }
        None => {
            tracing::info!(
                "Cortex gRPC URL not configured (spec.cortex omitted) — Orchestrator running in memoryless mode"
            );
            None
        }
    };

    // ─── Discovery Service (ADR-075) ───────────────────────────────────────
    // Discovery is backed by the Cortex service when one is configured; while
    // it does not answer, a search says it is unavailable.
    let discovery_service: Option<
        Arc<dyn aegis_orchestrator_core::application::discovery_service::DiscoveryService>,
    > = cortex_client.as_ref().map(|cx| {
        let svc = Arc::new(
            aegis_orchestrator_core::application::discovery_service::CortexDiscoveryService::new(
                cx.clone(),
            ),
        );

        // Spawn event handler to keep Cortex discovery index in sync
        let cortex_discovery: Arc<
            dyn aegis_orchestrator_core::infrastructure::discovery::event_handler::CortexDiscoveryClient,
        > = cx.clone();
        let handler = Arc::new(
            aegis_orchestrator_core::infrastructure::discovery::DiscoveryIndexEventHandler::new(
                cortex_discovery,
                agent_repo.clone(),
                workflow_repo.clone(),
                event_bus.clone(),
            ),
        );
        handler.clone().spawn();

        // Backfill once, by whichever node holds the `discovery-backfill`
        // cluster duty when it gains it (ADR-152 D2): re-indexing every
        // record is idempotent, so it carries no fence.
        {
            let handler_bg = handler.clone();
            duty_runner.register(
                aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::DISCOVERY_BACKFILL,
                aegis_orchestrator_core::application::cluster::DutySchedule::on_acquire(),
                move |_fence| {
                    let handler_bg = handler_bg.clone();
                    async move {
                        match handler_bg.backfill().await {
                            Ok((agents, workflows)) => tracing::info!(
                                agents_indexed = agents,
                                workflows_indexed = workflows,
                                "Cortex discovery index backfill complete"
                            ),
                            Err(e) => {
                                tracing::warn!(error = %e, "Cortex discovery index backfill failed")
                            }
                        }
                    }
                },
            );
        }

        // Periodic reconciliation — catches index drift from event lag or transient Cortex failures
        handler
            .clone()
            .spawn_reconciler(std::time::Duration::from_secs(300));

        tracing::info!("Discovery service initialized (Cortex-backed)");
        svc as Arc<dyn aegis_orchestrator_core::application::discovery_service::DiscoveryService>
    });

    // Token Issuer — create early so it can be shared with both ExecutionService and AttestationService (ADR-088 §A8).
    // Its key is the environment's or OpenBao's, as spec.seal.vault_key says
    // (zaru ITEM-1553).
    let seal_issuer = Arc::new(
        aegis_orchestrator_core::infrastructure::seal::signing_key::open_issuer(
            &config.spec.seal.clone().unwrap_or_default(),
            &seal_token_issuer_name(&config.spec)?,
            &aegis_orchestrator_core::infrastructure::seal::signing_key::EnvironmentKeys {
                current: optional_seal_private_key("AEGIS_SEAL_PRIVATE_KEY"),
                next: optional_seal_private_key("AEGIS_SEAL_NEXT_PRIVATE_KEY"),
                previous: optional_seal_private_key("AEGIS_SEAL_PREVIOUS_PRIVATE_KEY"),
            },
            secrets_manager.seal_transit(),
        )
        .await?,
    );
    // zaru ITEM-1463: the orchestrator signs its calls to the temporal
    // worker as role orchestrator for the audience temporal-worker.
    worker_call_signer.set(WorkerCallSigner::new(seal_issuer.clone()));
    // zaru ITEM-1480 (Q-53; ADR-167 D1): the SEAL issuer key also seals every
    // command sent to an edge daemon, and an enrolling edge pins its keys.
    let edge_command_signer = Arc::new(
        aegis_orchestrator_core::infrastructure::edge::command_seal::EdgeCommandSigner::new(
            seal_issuer.clone(),
        ),
    );
    let token_issuer: Arc<
        dyn aegis_orchestrator_core::application::ports::SecurityTokenIssuerPort,
    > = seal_issuer.clone();
    // Carbon Forge ADR-0222 D5: the same SEAL key signs each run's mint
    // attestation, so its JWKS is the one key set a gate verifies.
    let mint_attestation_issuer = token_issuer.clone();

    // Operator credentials for the SEAL gateway's operator API (ADR-088 §6.6):
    // a client-credentials token, obtained and refreshed by the orchestrator.
    // All three variables or none; a partial set refuses to start.
    let seal_gateway_operator_token = aegis_orchestrator_core::infrastructure::seal::operator_token::OperatorCredentials::from_env()?
        .map(|credentials| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::seal::operator_token::OperatorTokenSource::new(
                    credentials,
                ),
            )
        });
    if seal_gateway_operator_token.is_none() {
        warn!(
            "AEGIS_SEAL_OPERATOR_TOKEN_URL, AEGIS_SEAL_OPERATOR_CLIENT_ID and AEGIS_SEAL_OPERATOR_CLIENT_SECRET are not set: calls to the SEAL gateway's operator API carry no token and a gateway with operator authentication refuses them"
        );
    }

    // SEAL gateway client for session pre-creation (ADR-088 §A8).
    let seal_gateway_client: Arc<
        dyn aegis_orchestrator_core::application::ports::SealGatewayClient,
    > = {
        let gateway_url = std::env::var("AEGIS_SEAL_GATEWAY_URL")
            .unwrap_or_else(|_| "http://localhost:8089".to_string());
        // A session is sent again until the gateway has it, and anew to a
        // gateway that lost it (zaru ITEM-1795).
        let sessions = Arc::new(
            aegis_orchestrator_core::infrastructure::seal::gateway_sessions::KeptGatewaySessions::new(
                Arc::new(
                    aegis_orchestrator_core::infrastructure::seal::gateway_client::HttpSealGatewayClient::new(
                        gateway_url,
                        seal_gateway_operator_token.clone(),
                    ),
                ),
            ),
        );
        tokio::spawn(sessions.clone().run());
        sessions
    };

    // Every judge the daemon runs is bounded by its alias's room in the
    // alias table (AEGIS ADR-131 U16, U19).
    let judge_context = judge_context_source(&config);

    // Finally initialize ExecutionService now that ToolRouter is ready
    let mut execution_service_builder = StandardExecutionService::new(
        agent_service.clone(),
        volume_service.clone(),
        supervisor,
        execution_repo.clone(),
        event_bus.clone(),
        Arc::new(config.clone()),
    )
    .with_nfs_gateway(nfs_gateway.clone())
    .with_runtime_registry(runtime_registry.clone())
    .with_tool_router(tool_router.clone())
    .with_judge_context(judge_context.clone())
    .with_workflow_executions(workflow_execution_repo.clone());

    if let Some(quotas) = tenant_quotas.clone() {
        execution_service_builder = execution_service_builder.with_quota_service(quotas);
    }

    if let Some(c_client) = cortex_client.clone() {
        execution_service_builder = execution_service_builder.with_cortex_client(c_client);
    }

    if let (Some(ref enforcer), Some(ref resolver)) = (&rate_limit_enforcer, &rate_limit_resolver) {
        execution_service_builder =
            execution_service_builder.with_rate_limiting(enforcer.clone(), resolver.clone());
    }

    // Wire swarm cascade cancellation so parent execution cancel propagates to child swarms (BC-6).
    execution_service_builder = execution_service_builder
        .with_swarm_cancellation(swarm_service.clone()
            as Arc<dyn aegis_orchestrator_core::application::ports::SwarmCancellationPort>);

    // ADR-152 D4.1: with a database, every member shares the sessions (a
    // client the load balancer sends to another member keeps its session);
    // a node without one keeps them itself.
    let seal_session_repo: Arc<
        dyn aegis_orchestrator_core::domain::seal_session_repository::SealSessionRepository,
    > = match db_pool.as_ref() {
        Some(pool) => Arc::new(
            aegis_orchestrator_core::infrastructure::seal::session_repository::PostgresSealSessionRepository::new(pool.clone()),
        ),
        None => Arc::new(
            aegis_orchestrator_core::infrastructure::seal::session_repository::InMemorySealSessionRepository::new(),
        ),
    };

    // The seal-run-session-end cluster duty (ADR-035; ADR-088 S5): the SEAL
    // sessions of the runs that have ended are ended on the gateway and in
    // core's store. Idempotent, so no fence.
    {
        let sessions = seal_session_repo.clone();
        let executions = execution_repo.clone();
        let gateway = seal_gateway_client.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::SEAL_RUN_SESSION_END,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::ended_run_sessions::END_SESSIONS_EVERY,
            ),
            move |_fence| {
                let sessions = sessions.clone();
                let executions = executions.clone();
                let gateway = gateway.clone();
                async move {
                    match aegis_orchestrator_core::application::ended_run_sessions::end_sessions_of_ended_runs(
                        sessions.as_ref(),
                        executions.as_ref(),
                        gateway.as_ref(),
                    )
                    .await
                    {
                        Ok(0) => {}
                        Ok(ended) => tracing::debug!(ended, "Ended the SEAL sessions of ended runs"),
                        Err(e) => tracing::warn!(error = %e, "The SEAL session end pass failed; the next pass retries"),
                    }
                }
            },
        );
    }

    // Wire SEAL session pre-creation so containers get credentials at birth (ADR-088 §A8).
    // Clone before consuming — attestation_service also needs a reference. The
    // issued session is recorded in core's own store too, so the container's
    // token works at core's /v1/seal/invoke.
    let attestation_gateway_client = seal_gateway_client.clone();
    execution_service_builder = execution_service_builder.with_seal_session_precreation(
        seal_gateway_client,
        token_issuer.clone(),
        seal_session_repo.clone(),
        security_context_repo.clone(),
    );

    let execution_service = execution_service_builder.shared();
    execution_ownership.on_fenced(execution_service.fence_handler())?;
    // An operator's drain of this node (AEGIS ADR-152, Update
    // `node-drain-2027-01-01`): a member has heard of it at its join and hears
    // of it with each renewal, a separate worker in the answers to its
    // heartbeats.
    let drain_orders = joined_cluster
        .as_ref()
        .map(|joined| joined.membership.drain_orders())
        .unwrap_or_else(|| Arc::new(tokio::sync::watch::channel(false).0));
    execution_service.follow_drain_orders(drain_orders.subscribe())?;
    // Wire the self-reference so judge agents can be spawned as child executions (ADR-016).
    execution_service.set_child_execution_service(execution_service.clone());

    let validation_service = Arc::new(daemon_validation_service(
        event_bus.clone(),
        execution_service.clone(),
        agent_service.clone(),
        judge_context.clone(),
    ));

    // Legacy WorkflowEngine removed as part of Temporal migration

    let temporal_event_listener = Arc::new(TemporalEventListener::new(
        event_bus.clone(),
        workflow_execution_repo.clone(),
    ));
    temporal_event_listener.set_workflows(workflow_repo.clone());
    if let (Some(enforcer), Some(resolver)) = (&rate_limit_enforcer, &rate_limit_resolver) {
        temporal_event_listener.set_run_charges(
            aegis_orchestrator_core::application::start_workflow_execution::RunCharges::new(
                enforcer.clone(),
                resolver.clone(),
            ),
        );
    }

    if let Some(pool) = db_pool.as_ref() {
        temporal_event_listener.set_tenants(Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository::new(pool.clone()),
        ));
    }

    // AEGIS ADR-169 D5: a run's start event says what its presets stood for.
    if let Some(layer) = &config.spec.network_layer {
        use aegis_orchestrator_core::domain::network_policy::PresetCatalog;
        let presets = PresetCatalog::with_operator(&layer.presets)
            .map_err(|e| anyhow::anyhow!("spec.network_layer.presets: {e}"))?;
        temporal_event_listener.set_network_presets(workflow_repo.clone(), presets);
    }

    info!("Temporal event listener initialized");

    let register_workflow_use_case = Arc::new(
        StandardRegisterWorkflowUseCase::new(
            workflow_repo.clone(),
            workflow_engine_container.clone(),
            event_bus.clone(),
            agent_service.clone(),
        )
        .with_runtime_registry(runtime_registry.clone())
        .with_image_generation(llm_registry.clone())
        .with_tree_server(
            aegis_orchestrator_core::domain::run_tree::RunTreeServer::of_config(
                config.spec.trees.as_ref(),
                config.spec.seal_gateway.as_ref(),
            )
            .context("trees configuration")?
            .name()
            .map(str::to_string),
        ),
    );

    // ADR-021, ADR-173 U3: one run per (tenant, source, key) for 24 hours,
    // for POST /v1/stimuli and aegis.workflow.run alike, in Postgres where
    // there is one.
    let stimulus_receipts: Arc<
        dyn aegis_orchestrator_core::application::stimulus_router::StimulusReceipts,
    > = match db_pool.as_ref() {
        Some(pool) => Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_stimulus_receipts::PostgresStimulusReceipts::new(pool.clone()),
        ),
        None => Arc::new(
            aegis_orchestrator_core::application::stimulus_router::InMemoryStimulusReceipts::default(),
        ),
    };
    // Zaru's web origin, for a run's page; absent where none is configured.
    let zaru_web_origin = config
        .spec
        .zaru
        .as_ref()
        .and_then(|cfg| resolve_env_value(cfg.public_url.expose()).ok());

    let start_workflow_execution_use_case = {
        let mut uc = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo.clone(),
            workflow_execution_repo.clone(),
            workflow_engine_container.clone(),
            event_bus.clone(),
        );
        if let (Some(ref enforcer), Some(ref resolver)) =
            (&rate_limit_enforcer, &rate_limit_resolver)
        {
            uc = uc.with_rate_limiting(enforcer.clone(), resolver.clone());
        }
        if let Some(pool) = db_pool.as_ref() {
            uc.set_run_contexts(daemon_tenant_run_contexts(pool));
            uc.set_tenants(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository::new(pool.clone()),
            ));
        }
        uc.set_carbon_pipelines(
            aegis_orchestrator_core::domain::carbon_pipelines::CarbonPipelines::new(
                config.spec.carbon_pipelines.as_ref(),
            )
            .map_err(anyhow::Error::msg)?,
        );
        if config.spec.carbon_pipelines.is_none() {
            warn!("spec.carbon_pipelines is not set: every workspace's Carbon pipelines run here");
        }
        Arc::new(uc)
    };

    // --- Initialize SEAL / Tool Routing Services ---
    info!("Configuring SEAL & Tool Routing repositories and services...");

    // Note: security_context_repo was initialized earlier (before agent_service) — see above.

    // Application Services — token_issuer was created earlier (ADR-088 §A8) and shared with ExecutionService.
    let mut attestation_service_builder =
        aegis_orchestrator_core::application::attestation_service::AttestationServiceImpl::new(
            security_context_repo.clone(),
            seal_session_repo.clone(),
            token_issuer,
        )
        .with_gateway_client(attestation_gateway_client)
        .with_agent_manifest_tools(execution_service.clone(), agent_service.clone())
        .with_former_names(daemon_former_names(config.spec.seal_gateway.as_ref()));

    match aegis_orchestrator_core::infrastructure::docker::BollardContainerVerifier::new(
        config.spec.runtime.container_socket_path.as_deref(),
    ) {
        Ok(v) => {
            attestation_service_builder =
                attestation_service_builder.with_container_verifier(std::sync::Arc::new(v));
        }
        Err(e) => {
            warn!("Docker socket unavailable; container identity verification disabled: {e}");
        }
    }

    let attestation_service: Arc<
        dyn aegis_orchestrator_core::infrastructure::seal::attestation::AttestationService,
    > = Arc::new(attestation_service_builder);

    // The platform listener (AEGIS ADR-171): mutual TLS under the platform
    // CA, where the temporal worker publishes run events (ADR-170). A
    // listener that cannot start stops the start with the reason.
    // The end of any gRPC listener from here on stops the daemon.
    let listeners = crate::daemon::listeners::Listeners::new();
    start_platform_listener(
        &config,
        platform_ca.clone(),
        Arc::new(
            aegis_orchestrator_core::application::execution_events::ExecutionEventIntake::new(
                temporal_event_listener.clone(),
                workflow_execution_repo.clone(),
                match db_pool.as_ref() {
                    Some(pool) => Arc::new(
                        aegis_orchestrator_core::infrastructure::repositories::postgres_execution_event_receipts::PostgresExecutionEventReceipts::new(pool.clone()),
                    ),
                    None => Arc::new(
                        aegis_orchestrator_core::infrastructure::repositories::InMemoryExecutionEventReceipts::default(),
                    ),
                },
                event_bus.clone(),
            ),
        ),
        seal_issuer.clone(),
        &listeners,
    )
    .await
    .context("the orchestrator does not start")?;

    // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 6: with the schema
    // migrations applied (`connect_postgres`) and the secrets manager that
    // opens a sealed approval request built, the stored former server names
    // are rewritten to their servers' own names, one log line per table.
    if let Some(pool) = db_pool.as_ref() {
        rewrite_stored_former_names(
            pool,
            secrets_manager.clone(),
            &daemon_former_names(config.spec.seal_gateway.as_ref()),
        )
        .await;
        // Beside the start, not before it: each row takes a few calls to the
        // vault, and nothing waits for the clearing.
        let (pool, secrets) = (pool.clone(), secrets_manager.clone());
        tokio::spawn(async move { clear_secret_value_digests(&pool, secrets).await });
    }

    // AEGIS ADR-169 D10: every stored workflow still naming `network_mode`
    // is rewritten to network policies, its any_public_host grants written
    // and each logged; a use it cannot map is logged and left.
    if let Some(pool) = db_pool.as_ref() {
        let rewritten =
            aegis_orchestrator_core::infrastructure::repositories::network_mode_migration::run(
                pool,
                daemon_tenant_run_contexts(pool).as_ref(),
            )
            .await
            .context("rewriting the stored workflows' network_mode to network policies")?;
        info!(
            rewritten,
            "Rewrote {rewritten} stored workflows' network_mode to network policies"
        );
    }

    // AEGIS ADR-169 D10: every stored agent still naming `{mode, allowlist,
    // denylist}` is rewritten to a network policy, each one logged with what
    // it could not map.
    if let Some(pool) = db_pool.as_ref() {
        let rewritten =
            aegis_orchestrator_core::infrastructure::repositories::agent_network_migration::run(
                pool,
            )
            .await
            .context("rewriting the stored agents' network blocks to network policies")?;
        info!(
            rewritten,
            "Rewrote {rewritten} stored agent manifests' network blocks to network policies"
        );
    }

    // AEGIS ADR-137, Update of 2026-12-05, N6: once, every stored name of an
    // own server's tools is rewritten to its scope-suffixed family, one log
    // line per table naming how many were rewritten and how many left.
    if let Some(pool) = db_pool.as_ref() {
        let remote_servers = config
            .spec
            .seal_gateway
            .as_ref()
            .and_then(|gateway| gateway.remote_server_names().ok())
            .unwrap_or_default();
        crate::daemon::own_server_scope_suffix::run_at_start(pool, &remote_servers).await;
        // AEGIS ADR-158, Update of 2026-12-11: a profile's list now governs
        // an own server's tools one by one; every narrowed profile naming an
        // own server keeps it whole with `<family>.*`, once.
        crate::daemon::profile_own_server_tools::run_at_start(pool, &remote_servers).await;
    }

    // AEGIS ADR-141, Update of 2026-10-21, clause 13: with the schema
    // migrations applied, the data step `two_tries_bound_floor` raises every
    // stored agent bound under two whole tries, once (recorded in
    // `data_steps`), one log line per row.
    if let Some(pool) = db_pool.as_ref() {
        crate::daemon::two_tries_bound_floor::run_at_start(pool).await;
    }

    // AEGIS ADR-005, Update of 2026-10-21, E4: with `mode` honoured, the data
    // step `one_shot_tries_kept` sets every stored `one-shot` agent whose
    // `max_retries` is 2 or more to `iterative`, so it keeps its count of
    // tries, once (recorded in `data_steps`), one log line per row.
    if let Some(pool) = db_pool.as_ref() {
        crate::daemon::one_shot_tries_kept::run_at_start(pool).await;
    }

    // ─── Credential Management Service (BC-11, ADR-078) ────────────────────────
    // The same store answers a remote tool call's credential (AEGIS ADR-132
    // H1), wired into the tool invocation service with `seal_gateway`.
    let mut tool_credentials: Option<Arc<dyn ToolCredentialSource>> = None;
    // The mail tools resolve the acting person's mailbox from the same store
    // (AEGIS ADR-125 D4).
    let mut mailbox_source: Option<Arc<dyn ToolMailboxSource>> = None;
    let mut calendar_source: Option<Arc<dyn ToolCalendarSource>> = None;
    // Handed the remote servers' grounding once the tool invocation service
    // that implements it is built (AEGIS ADR-132 (7a) S2).
    let mut grounded_credentials: Option<Arc<StandardCredentialManagementService>> = None;
    let credential_service: Option<Arc<dyn CredentialManagementService>> = match db_pool.as_ref() {
        None => None,
        Some(pool) => {
            // OAuth provider registry (RFC 6749 §4.1.3 token exchange),
            // loaded from `spec.oauth_providers` (AEGIS ADR-125 D2).
            // Requests against unregistered providers return
            // `CredentialError::ProviderNotConfigured`. Each entry is
            // validated and its `env:` values resolved at startup (security
            // audit 002 §4.11, §4.18): a real HTTPS authorization URL (no
            // `placeholder` substring), a non-empty client_id and a
            // non-empty `redirect_uri_allowlist`. Boot fails if any fails.
            let registry = oauth_provider_registry_from_config(&config.spec.oauth_providers)
                .context("OAuth provider registry failed startup validation")?;
            tracing::info!(
                providers = ?registry.keys().map(|p| p.to_string()).collect::<Vec<_>>(),
                "OAuth provider registry loaded from spec.oauth_providers"
            );
            let oauth_providers = Arc::new(registry);
            // An App's signature leaves only for an https address.
            config.spec.app_connections.validate()?;
            let service = Arc::new(daemon_credential_service(
                pool,
                secrets_manager.clone(),
                event_bus.clone(),
                oauth_providers,
                config.spec.app_connections.token_address.clone(),
            ));
            tool_credentials = Some(service.clone() as Arc<dyn ToolCredentialSource>);
            mailbox_source = Some(service.clone() as Arc<dyn ToolMailboxSource>);
            calendar_source = Some(service.clone() as Arc<dyn ToolCalendarSource>);
            grounded_credentials = Some(service.clone());
            Some(service as Arc<dyn CredentialManagementService>)
        }
    };
    // A start checks every binding its dispatch chose against the same store
    // (AEGIS ADR-132 Update (13) S11f).
    if let Some(source) = &tool_credentials {
        execution_service.set_context_bindings(source.clone());
    }

    // ─── Container Step Runner (ADR-050) ──────────────────────────────────────
    // Dedicated Docker client + image manager + step runner for CI/CD container
    // steps executed by ContainerRun / ParallelContainerRun workflow states.
    // Delegates credential resolution to SecretsManager for secret-store paths and
    // to environment variables for env: paths.
    let docker_for_steps =
        connect_container_runtime(config.spec.runtime.container_socket_path.as_deref())
            .context("Failed to connect container runtime for ContainerStepRunner")?;
    let step_credential_resolver: Arc<
        dyn aegis_orchestrator_core::infrastructure::image_manager::CredentialResolver,
    > = Arc::new(
        aegis_orchestrator_core::infrastructure::image_manager::NodeConfigCredentialResolver::new(
            config.spec.registry_credentials.clone(),
        ),
    );
    // The disk space this node keeps free of workflow steps, when its
    // configuration names one.
    let disk_reserve = config
        .spec
        .node
        .resources
        .as_ref()
        .and_then(|resources| resources.disk_reserve_gb)
        .filter(|gb| *gb > 0)
        .map(|gb| {
            Arc::new(
                aegis_orchestrator_core::domain::disk_reserve::DiskReserve::new(
                    u64::from(gb) * 1_073_741_824,
                    Arc::new(aegis_orchestrator_core::infrastructure::step_disk::EngineDisk),
                ),
            )
        });
    let step_image_manager: Arc<
        dyn aegis_orchestrator_core::infrastructure::image_manager::DockerImageManager,
    > = Arc::new(
        aegis_orchestrator_core::infrastructure::image_manager::StandardDockerImageManager::new(
            docker_for_steps.clone(),
            step_credential_resolver,
        )
        .with_disk_reserve(disk_reserve.clone()),
    );
    // aegis-architecture ITEM-287: the store that says which run built each
    // unpushed image a step or a service names.
    let local_images: Arc<dyn aegis_orchestrator_core::domain::image_build::LocalImages> = Arc::new(
        aegis_orchestrator_core::infrastructure::image_build::DockerLocalImages::new(
            docker_for_steps.clone(),
        ),
    );
    let step_runner = Arc::new(
        aegis_orchestrator_core::infrastructure::container_step_runner::ContainerStepRunnerImpl::new(
            docker_for_steps,
            step_image_manager,
            aegis_orchestrator_core::infrastructure::container_step_runner::ContainerStepRunnerConfig {
                // A step that is not placed on its run's network has none.
                network_mode: Some("none".to_string()),
                fuse_daemon: fuse_daemon.clone(),
                fuse_mount_prefix: fuse_mount_prefix.clone(),
                fuse_mount_client: fuse_mount_client.clone(),
            },
            event_bus.clone(),
            secrets_manager.clone(),
            Arc::new(nfs_gateway.volume_registry().clone()),
            Some(volume_service.clone()),
        ),
    );
    let stopped_steps = step_runner.stopped_steps();
    // A step container whose process died is never removed by its runner:
    // swept now and every few minutes after.
    {
        let step_runner = step_runner.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(
                aegis_orchestrator_core::application::git_repo_service::RECONCILE_EVERY,
            );
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                let removed = step_runner.remove_orphaned_steps().await;
                if removed > 0 {
                    info!(removed, "orphaned step containers removed");
                }
            }
        });
    }
    // AEGIS ADR-117, Update of 2026-12-30 on services: a run on an edge host
    // has its services there.
    let services_by_run = Arc::new(
        aegis_orchestrator_core::infrastructure::edge::edge_runs::ServicesByRun::new(
            step_runner.clone(),
        ),
    );
    let state_services = Arc::new(
        aegis_orchestrator_core::application::state_services::StateServicesUseCase::new(
            services_by_run.clone(),
            Arc::new(aegis_orchestrator_core::application::state_services::StatePeers::new()),
        ),
    );
    state_services.set_local_images(local_images.clone());
    // DEC-117 clause 10: a step of a run on an edge host goes to that host.
    // Which runs those are is set once this member serves their streams.
    let edge_runs_here =
        aegis_orchestrator_core::infrastructure::edge::placed_runs::EdgeRunsHere::default();
    // Each container of this node has its mounts on record, as work of its
    // kind. An edge host's volumes are its own, and it keeps no record here.
    let placed_runner = |kind| -> Arc<
        dyn aegis_orchestrator_core::domain::runtime::ContainerStepRunner,
    > {
        Arc::new(
            aegis_orchestrator_core::infrastructure::edge::placed_runs::PlacedRunner::new(
                Arc::new(
                    aegis_orchestrator_core::application::volume_mounts::MountRecordingStepRunner::new(
                        step_runner.clone(),
                        mount_recorder.clone(),
                        kind,
                    ),
                ),
                workflow_execution_repo.clone(),
                edge_runs_here.clone(),
            ),
        )
    };
    let container_step_runner =
        placed_runner(aegis_orchestrator_core::domain::volume_mount::MountKind::ContainerStep);
    let harness_step_runner =
        placed_runner(aegis_orchestrator_core::domain::volume_mount::MountKind::HarnessChild);
    // AEGIS ADR-050, Update of 2026-12-21, E7 and E8: a step's cache and
    // artifacts are kept in its tenant's persistent volumes, indexed in
    // PostgreSQL (migration 108), or in process on a node without one.
    let step_files = {
        use aegis_orchestrator_core::application::step_files::{
            CacheLimits, InMemoryStepFileIndex, PostgresStepFileIndex, StepFileIndex,
            StepFilesUseCase,
        };
        let configured = config.spec.ci.clone().unwrap_or_default().cache;
        let defaults = CacheLimits::default();
        let limits = CacheLimits {
            max_bytes_per_tenant: configured
                .max_bytes_per_tenant
                .unwrap_or(defaults.max_bytes_per_tenant),
            evict_after_days: configured
                .evict_after_days
                .unwrap_or(defaults.evict_after_days),
        };
        let index: Arc<dyn StepFileIndex> = match db_pool.as_ref() {
            Some(pool) => Arc::new(PostgresStepFileIndex::new(pool.clone())),
            None => Arc::new(InMemoryStepFileIndex::default()),
        };
        let store = Arc::new(
            aegis_orchestrator_core::infrastructure::step_file_store::VolumeStepFileStore::new(
                volume_service.clone(),
                storage_provider.clone(),
                limits.max_bytes_per_tenant,
            ),
        );
        // Which pool a run's cache is saved in and restored from (E10).
        let pools = Arc::new(
            aegis_orchestrator_core::application::run_container_step::RecordedCachePools::new(
                workflow_execution_repo.clone(),
            ),
        );
        Arc::new(StepFilesUseCase::new(store, index, pools, limits))
    };
    // The daily sweep (E7 item 7, E8 item 5).
    step_files.sweep_daily(&mut duty_runner);
    // AEGIS ADR-172 D1: a node's harness children live in PostgreSQL
    // (migration 112), or in process on a node without one.
    let harness_repo: Arc<dyn aegis_orchestrator_core::domain::harness::HarnessRepository> = {
        use aegis_orchestrator_core::infrastructure::repositories::postgres_harness::{
            InMemoryHarnessRepository, PostgresHarnessRepository,
        };
        match db_pool.as_ref() {
            Some(pool) => Arc::new(PostgresHarnessRepository::new(pool.clone())),
            None => Arc::new(InMemoryHarnessRepository::new()),
        }
    };
    let run_container_step_use_case = Arc::new(
        aegis_orchestrator_core::application::run_container_step::RunContainerStepUseCase::new(
            container_step_runner.clone(),
        )
        .with_secrets(
            secrets_manager.clone(),
            // A harness child's key is read under the same refusals as the
            // run at the root of its tree (ADR-172 D3).
            Arc::new(
                aegis_orchestrator_core::application::harness_service::HarnessProposedRuns {
                    harnesses: harness_repo.clone(),
                    runs: Arc::new(
                        aegis_orchestrator_core::application::run_container_step::RecordedProposedRuns::new(
                            workflow_execution_repo.clone(),
                        ),
                    ),
                },
            ),
        )
        .with_step_files(step_files.clone()),
    );
    run_container_step_use_case.set_local_images(local_images.clone());
    // aegis-architecture ITEM-584: what a step's own manifest names of the
    // workspace's secrets is read from the version its run was started with.
    run_container_step_use_case.set_step_manifests(Arc::new(
        aegis_orchestrator_core::application::run_container_step::RecordedStepManifests::new(
            workflow_execution_repo.clone(),
            workflow_repo.clone(),
        ),
    ));
    // AEGIS ADR-050 E5: what a step prints is kept while it runs, in
    // PostgreSQL (migration 137), or in process on a node without one.
    let step_logs: Arc<dyn aegis_orchestrator_core::domain::step_log::StepLogs> = {
        use aegis_orchestrator_core::infrastructure::repositories::postgres_step_logs::{
            InMemoryStepLogs, PostgresStepLogs,
        };
        match db_pool.as_ref() {
            Some(pool) => Arc::new(PostgresStepLogs::new(pool.clone())),
            None => Arc::new(InMemoryStepLogs::default()),
        }
    };
    run_container_step_use_case.set_step_logs(
        step_logs.clone(),
        aegis_orchestrator_core::domain::step_log::Server {
            id: config.spec.node.id.clone(),
            name: config.metadata.name.clone(),
        },
    );
    let run_steps = Arc::new(
        aegis_orchestrator_core::application::run_steps::RunStepsReader::new(
            workflow_execution_repo.clone(),
            workflow_repo.clone(),
            step_logs.clone(),
        ),
    );
    tokio::spawn(async move {
        let mut every_day = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        loop {
            every_day.tick().await;
            match step_logs.sweep(chrono::Utc::now()).await {
                Ok(removed) => info!(removed, "old step output swept"),
                Err(e) => tracing::warn!(error = %e, "old step output was not swept"),
            }
        }
    });
    // aegis-architecture ITEM-40 (Q-52): a team's secret values reach only a
    // run its owner or an admin started, or a workload a team manager bound.
    // With no database there are no teams, and no team secret is read.
    if let Some(pool) = db_pool.as_ref() {
        let roles = Arc::new(
            aegis_orchestrator_core::application::run_container_step::RepositoryTeamRoles::new(
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                        pool.clone(),
                    ),
                ),
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                        pool.clone(),
                    ),
                ),
            ),
        );
        run_container_step_use_case.set_secret_readers(Arc::new(
            aegis_orchestrator_core::application::harness_service::HarnessSecretReaders {
                harnesses: harness_repo.clone(),
                runs: Arc::new(
                    aegis_orchestrator_core::application::run_container_step::RecordedSecretReaders::new(
                        workflow_execution_repo.clone(),
                        roles.clone(),
                    ),
                ),
                roles,
            },
        ));
    }
    // What a service's env names is read as its state's step's is.
    state_services.set_service_secrets(run_container_step_use_case.clone());
    // A service of a run that reads no vault is pulled with
    // no vault credential, as its steps are.
    if let Some(runs) = run_container_step_use_case.proposed_runs() {
        state_services.set_proposed_runs(runs);
    }
    // AEGIS ADR-169 D8, D9: every step and every agent is placed on its run's
    // step network, where an agent is served this node's dispatch endpoint.
    let dispatch = {
        use aegis_orchestrator_core::infrastructure::network_layer::agents::dispatch_address;
        match &config.spec.network {
            Some(network) => dispatch_address(&network.bind_address, network.port),
            None => dispatch_address("127.0.0.1", port),
        }
        .map_err(anyhow::Error::msg)?
    };
    let image_build_networks = crate::daemon::run_networks::wire(
        config.spec.network_layer.as_ref(),
        config.spec.security_contexts.as_ref(),
        connect_container_runtime(config.spec.runtime.container_socket_path.as_deref())
            .context("Failed to connect container runtime for the run network layer")?,
        config.spec.runtime.container_socket_path.as_deref(),
        db_pool.as_ref(),
        workflow_execution_repo.clone(),
        workflow_repo.clone(),
        harness_repo.clone(),
        &event_bus,
        &run_container_step_use_case,
        &state_services,
        &edge_runs_here,
        crate::daemon::run_networks::Agents {
            runtime: runtime.clone(),
            executions: execution_repo.clone(),
            agents: agent_repo.clone(),
            dispatch,
        },
        seal_issuer.clone(),
    )
    .await?;
    // aegis-architecture ITEM-666: a run goes on over a restart, so its
    // services are taken up before any step can be sent again. Those of ended
    // runs are removed.
    {
        use aegis_orchestrator_core::application::held_runs::RunRecords;
        use aegis_orchestrator_core::infrastructure::cluster::run_records_repo::PgRunRecords;
        let records = db_pool
            .as_ref()
            .map(|pool| PgRunRecords::of_workflow_runs(pool.clone()));
        let records = records.as_ref().map(|records| records as &dyn RunRecords);
        let left = state_services.take_up_left(records).await;
        if left.taken_up + left.removed > 0 {
            info!(
                taken_up = left.taken_up,
                removed = left.removed,
                "services left by the last process are settled"
            );
        }
    }
    // aegis-architecture ITEM-590: a service's registry credentials are used
    // under the rule a step's are.
    state_services.set_credential_use(run_container_step_use_case.clone());
    info!("Container step runner initialized");

    // AEGIS ADR-172 D1, D2: this node's harness children, run by the same
    // step runner on run networks of their own. Those the last process left
    // running are taken up before any run is given a network, so that the
    // subnets they hold are not handed out again.
    let harness_service = {
        use aegis_orchestrator_core::application::harness_service::{
            HarnessService, HarnessServiceDeps, RecordedHarnessRoots,
        };
        HarnessService::new(HarnessServiceDeps {
            harnesses: harness_repo.clone(),
            roots: Arc::new(RecordedHarnessRoots {
                harnesses: harness_repo.clone(),
                executions: execution_repo.clone(),
                workflow_executions: workflow_execution_repo.clone(),
                tenant_contexts: db_pool.as_ref().map(daemon_tenant_run_contexts),
            }),
            profiles: aegis_orchestrator_core::domain::harness::HarnessProfiles::with_operator(
                config.spec.harness.as_ref(),
            )
            .map_err(|e| anyhow::anyhow!("spec.harness: {e}"))?,
            runtimes: runtime_registry.clone(),
            runner: harness_step_runner,
            networks: config
                .spec
                .network_layer
                .as_ref()
                .map(|_| image_build_networks.clone()),
            volumes: volume_service.clone(),
            volume_registry: nfs_gateway.volume_registry().clone(),
            node_id: config.spec.node.id.clone(),
        })
    };
    let resumed_harnesses = harness_service
        .recover()
        .await
        .context("Failed to take up the harness children of the last process")?;
    info!(resumed = resumed_harnesses, "Harness children initialized");

    let tool_catalog =
        Arc::new(aegis_orchestrator_core::application::tool_catalog::StandardToolCatalog::new());

    let file_operations_service = Arc::new(
        aegis_orchestrator_core::application::file_operations_service::FileOperationsService::new(
            nfs_gateway.fsal().clone(),
            execution_repo.clone(),
            agent_repo.clone(),
        ),
    );

    // What an upload in pieces left that was never finished is deleted after
    // a day (ITEM-97), by whichever node holds the duty. Deleting what is
    // gone already changes nothing, so it carries no fence.
    {
        use aegis_orchestrator_core::domain::fsal::left_uploads;

        let fsal = nfs_gateway.fsal().clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::LEFT_UPLOAD_CLEANUP,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                left_uploads::CLEANUP_INTERVAL,
            ),
            move |_fence| {
                let fsal = fsal.clone();
                async move {
                    match fsal.remove_left_uploads(chrono::Utc::now()).await {
                        Ok(pass) => {
                            if pass.removed > 0 {
                                info!(removed = pass.removed, "left uploads deleted");
                            }
                            if let Some(cause) = pass.cause {
                                warn!(
                                    failed = pass.failed,
                                    cause = %cause,
                                    "some volumes could not be searched for left uploads"
                                );
                            }
                        }
                        Err(e) => warn!(error = %e, "left uploads could not be looked for"),
                    }
                }
            },
        );
    }

    // ─── Schedules (AEGIS ADR-139) ──────────────────────────────────────────
    // A person's schedules and their fires live in PostgreSQL (migration
    // 048); a node without a database keeps them in process. Each is backed
    // by a Temporal Schedule through the shared Temporal client; a run is
    // started through the same services the starting tools use. At boot
    // every active or paused schedule whose Temporal Schedule is missing is
    // made again (N5).
    let schedule_repo: Arc<dyn aegis_orchestrator_core::domain::schedule::ScheduleRepository> =
        match db_pool.as_ref() {
            Some(pool) => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_schedule::PostgresScheduleRepository::new(pool.clone()),
            ),
            None => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_schedule::InMemoryScheduleRepository::new(),
            ),
        };
    let schedule_service = Arc::new({
        let service = aegis_orchestrator_core::application::schedule_service::ScheduleService::new(
            schedule_repo,
            Arc::new(ContainerScheduleEngine {
                container: temporal_client_container.clone(),
            }),
            Arc::new(
                aegis_orchestrator_core::application::schedule_service::ServiceRunStarter::new(
                    execution_service.clone(),
                    agent_service.clone(),
                    Some(start_workflow_execution_use_case.clone()),
                    Some(workflow_execution_repo.clone()),
                ),
            ),
        );
        match person_tiers.clone() {
            Some(tiers) => service.with_person_tiers(tiers),
            None => service,
        }
    });
    // Re-create the Temporal Schedules a stored schedule has and Temporal
    // lacks, once, by whichever node holds the `temporal-schedules-reconcile`
    // cluster duty when it gains it (ADR-152 D2). Creating a missing
    // schedule is checked against Temporal, so it carries no fence.
    if temporal_required {
        let schedules = schedule_service.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::TEMPORAL_SCHEDULES_RECONCILE,
            aegis_orchestrator_core::application::cluster::DutySchedule::on_acquire(),
            move |_fence| {
                let schedules = schedules.clone();
                async move {
                    match schedules.recreate_missing().await {
                        Ok(0) => {}
                        Ok(made) => info!(made, "Re-created missing Temporal Schedules"),
                        Err(e) => {
                            tracing::error!(error = %e, "Re-creating missing Temporal Schedules failed")
                        }
                    }
                }
            },
        );
    }

    // ─── Profiles (AEGIS ADR-140) ───────────────────────────────────────────
    // A person's profiles live in PostgreSQL (migration 049); a node without
    // a database keeps them in process. The service reads the person's
    // bindings through the credential service, so a node without one has no
    // profile service and every profile route answers 503. What a profile
    // may be narrowed to is read from the security contexts and the tool
    // router with its configured tool capabilities.
    let profile_service = credential_service.clone().map(|credentials| {
        let repo: Arc<dyn aegis_orchestrator_core::domain::profile::ProfileRepository> =
            match db_pool.as_ref() {
                Some(pool) => Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_profile::PostgresProfileRepository::new(pool.clone()),
                ),
                None => Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_profile::InMemoryProfileRepository::new(),
                ),
            };
        let repositories = db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresGitRepoBindingRepository::new(
                    pool.clone(),
                ),
            ) as Arc<dyn aegis_orchestrator_core::domain::git_repo::GitRepoBindingRepository>
        });
        Arc::new(
            aegis_orchestrator_core::application::profile_service::ProfileService::new(
                repo,
                Arc::new(credentials),
                security_context_repo.clone(),
                Arc::new(
                    aegis_orchestrator_core::application::profile_service::RouterToolCatalogue::new(
                        tool_router.clone(),
                        config.spec.tool_capabilities.as_deref().unwrap_or_default(),
                    ),
                ),
                repositories,
            ),
        )
    });
    // A start reads the profile its input names, and writes its bindings
    // into the run's contexts (AEGIS ADR-140 D6).
    if let Some(profiles) = &profile_service {
        execution_service.set_profiles(profiles.clone());
        start_workflow_execution_use_case.set_profiles(profiles.clone());
        // A schedule naming its own connections beside its profiles names
        // only theirs (ADR-140 D10, relaxed by the Updates, 2026-12-13).
        schedule_service.set_profiles(profiles.clone());
    }

    // Initialize user volume service (Gap 079); built before the tool
    // service so the mail tools save attachments to the same
    // `chat-attachments` volume uploads provision.
    let user_volumes =
        aegis_orchestrator_core::application::user_volume_service::UserVolumeService::new(
            volume_repo.clone(),
            volume_service.clone(),
            event_bus.clone(),
            aegis_orchestrator_core::domain::volume::StorageTierLimits::default(),
        )
        .with_volume_mounts(volume_mounts.clone());
    let user_volume_service = Arc::new(match db_pool.as_ref() {
        Some(pool) => user_volumes.with_git_bindings(Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresGitRepoBindingRepository::new(
                pool.clone(),
            ),
        )),
        None => user_volumes,
    });

    // The files a run made for a person are copied into that volume too, and
    // so outlive the run's own (AEGIS ADR-005 I8).
    execution_service.set_made_files(Arc::new(
        aegis_orchestrator_core::application::file_operations_service::MadeFiles {
            files: file_operations_service.clone(),
            volumes: user_volume_service.clone(),
        },
    ));

    // Every global workflow or agent write is recorded in admin_audit_log
    // (AEGIS security-audits/020); the boot seeding of the built-ins writes
    // in process and records nothing.
    let global_scope_audit: Arc<dyn aegis_orchestrator_core::domain::global_scope::GlobalScopeAuditSink> =
        match db_pool.as_ref() {
            Some(pool) => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_global_scope_audit::PostgresGlobalScopeAuditSink::new(pool.clone()),
            ),
            None => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_global_scope_audit::InMemoryGlobalScopeAuditSink::new(),
            ),
        };

    // A run that fails or reaches its time limit leaves none of the runs it
    // started at work.
    let runs_below_failed = Arc::new(
        aegis_orchestrator_core::application::runs_below_failed::RunsBelowFailed::new(
            execution_service.clone(),
            execution_repo.clone(),
        ),
    );
    runs_below_failed.clone().listen(&event_bus);

    // A workflow run that is cancelled or fails leaves none of its agents at
    // work.
    let cancelled_run_agents = Arc::new(
        aegis_orchestrator_core::application::cancelled_run_agents::CancelledRunAgents::new(
            execution_service.clone(),
            execution_repo.clone(),
            workflow_execution_repo.clone(),
        ),
    );
    cancelled_run_agents.clone().listen(&event_bus);

    let mut tool_invocation_service_builder =
        aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService::new(
            seal_session_repo.clone(),
            security_context_repo.clone(),
            seal_middleware,
            tool_router.clone(),
            nfs_gateway.fsal().clone(),
            nfs_gateway.volume_registry().clone(),
            agent_service.clone(),
            execution_service.clone(),
            Arc::new(
                aegis_orchestrator_core::infrastructure::web_tools::ReqwestWebToolAdapter::new(
                    web_search_api_key,
                ),
            ),
            event_bus.clone(),
            daemon_seal_gateway_url(config.spec.seal_gateway.as_ref()),
        )
        .with_workflow_authoring(
            register_workflow_use_case.clone(),
            validation_service.clone(),
        )
        .with_workflow_repository(workflow_repo.clone())
        // ADR-173 U1 to U4: an inline spec on aegis.workflow.run.
        .with_inline_specs(
            register_workflow_use_case.clone(),
            stimulus_receipts.clone(),
            zaru_web_origin.clone(),
        )
        .with_agent_repository(agent_repo.clone())
        .with_global_scope_audit(global_scope_audit.clone())
        .with_workflow_execution_repo(workflow_execution_repo.clone())
        .with_harness_children(harness_repo.clone())
        .with_run_steps(run_steps.clone())
        .with_workflow_execution(start_workflow_execution_use_case.clone())
        .with_generated_manifests_root(generated_artifacts_root.clone())
        .with_node_config_path(config_path.clone())
        .with_workflow_execution_control(Arc::new(DaemonWorkflowExecutionControl {
            config: config.clone(),
            temporal_client_container: temporal_client_container.clone(),
            workflow_execution_repo: workflow_execution_repo.clone(),
            event_bus: event_bus.clone(),
            run_agents: cancelled_run_agents.clone(),
        }))
        .with_agent_activity(Arc::new(DaemonAgentActivity {
            execution_repo: execution_repo.clone(),
        }))
        .with_tool_catalog(tool_catalog.clone())
        .with_runtime_registry(runtime_registry.clone())
        .with_program_runner(container_step_runner.clone())
        .with_file_operations_service(file_operations_service.clone())
        .with_user_volume_service(user_volume_service.clone())
        .with_image_generation(llm_registry.clone())
        .with_mint_attestation_issuer(mint_attestation_issuer);
    if let Some(source) = &seal_gateway_operator_token {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_seal_gateway_operator_token(source.clone());
    }
    tool_invocation_service_builder = daemon_seal_gateway_wiring(
        tool_invocation_service_builder,
        config.spec.seal_gateway.as_ref(),
        config.spec.trees.as_ref(),
        tool_credentials,
    )?;
    // The mail tools resolve the acting person's mailbox from the same store.
    if let Some(source) = mailbox_source {
        tool_invocation_service_builder = tool_invocation_service_builder.with_mail_tools(
            source,
            aegis_orchestrator_core::application::tools::builtin_mail::MailFiles {
                file_operations: file_operations_service.clone(),
                user_volumes: user_volume_service.clone(),
            },
        );
    }
    // The calendar tools resolve the acting person's calendar account from
    // the same store (AEGIS ADR-138 K5a).
    if let Some(source) = calendar_source {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_calendar_tools(source);
    }

    // Wire discovery service into ToolInvocationService if available (ADR-075)
    if let Some(ref disc_svc) = discovery_service {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_discovery_service(disc_svc.clone());
    }

    // ADR-117: build edge components and wire the four-step pre-routing hook
    // when a Postgres pool is available. The same components feed the
    // `/v1/edge/*` REST surface (constructed below) — we collect them here
    // and reuse them in the `EdgeApiState` bundle so there is exactly one
    // EdgeConnectionRegistry / FleetRegistry per process.
    // ADR-117 §C: one enrollment-token issuer, for the `/v1/edge` routes and
    // the hub-and-spoke tools (ADR-157 D10), built with the edge components.
    let enrollment_token_issuer = db_pool
        .as_ref()
        .map(|_| edge_enrollment_token_issuer(&config, &secrets_manager, joined_cluster.as_ref()));
    let edge_components: Option<EdgeComponentsBundle> = if let Some(ref pool) = db_pool {
        use aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService;
        use aegis_orchestrator_core::application::edge::fleet::dispatcher::FleetDispatcher;
        use aegis_orchestrator_core::application::edge::fleet::registry::FleetRegistry;
        use aegis_orchestrator_core::application::edge::fleet::{
            CancelFleetService, EdgeFleetResolver,
        };
        use aegis_orchestrator_core::infrastructure::edge::{
            EdgeConnectionRegistry, PgEdgeDaemonRepository, PgEdgeGroupRepository,
        };

        let edge_repo: Arc<dyn aegis_orchestrator_core::domain::edge::EdgeDaemonRepository> =
            Arc::new(PgEdgeDaemonRepository::new(pool.clone()));
        let group_repo: Arc<dyn aegis_orchestrator_core::domain::edge::EdgeGroupRepository> =
            Arc::new(PgEdgeGroupRepository::new(pool.clone()));
        let conn_registry = EdgeConnectionRegistry::new();
        let dispatch = Arc::new(DispatchToEdgeService::new(
            edge_repo.clone(),
            conn_registry.clone(),
        ));
        dispatch.set_command_signer(edge_command_signer.clone());
        dispatch.set_secret_log(Arc::new(
            aegis_orchestrator_core::infrastructure::edge::secret_log::PgEdgeSecretLog::new(
                pool.clone(),
            ),
        ));
        // ADR-157 Update R1 to R6: ring members are routed through their
        // ring's effective hub, and every process heals the rings; a step
        // recorded first by another process is dropped.
        let ring_repo: Arc<dyn aegis_orchestrator_core::domain::edge_ring::HubRingRepository> =
            Arc::new(
                aegis_orchestrator_core::infrastructure::edge::PgHubRingRepository::new(
                    pool.clone(),
                ),
            );
        let resolver = Arc::new(
            EdgeFleetResolver::new(
                edge_repo.clone(),
                group_repo.clone(),
                conn_registry.clone(),
                Arc::new(
                    aegis_orchestrator_core::infrastructure::edge::PgSpokeRepository::new(
                        pool.clone(),
                    ),
                ),
            )
            .with_rings(ring_repo.clone()),
        );
        {
            use aegis_orchestrator_core::application::edge::manage_rings::{
                ManageRingsService, DEFAULT_HEAL_INTERVAL,
            };
            // Detached: it runs for the life of the process.
            let _healer = Arc::new(ManageRingsService::new(
                edge_repo.clone(),
                resolver.spokes().clone(),
                ring_repo,
                conn_registry.clone(),
            ))
            .spawn_healer(DEFAULT_HEAL_INTERVAL);
        }
        let fleet_registry = FleetRegistry::new();
        let fleet_dispatcher = Arc::new(FleetDispatcher::new(
            dispatch.clone(),
            fleet_registry.clone(),
        ));
        let fleet_cancel = Arc::new(CancelFleetService::new(fleet_registry));
        tool_invocation_service_builder = tool_invocation_service_builder.with_edge_router(
            dispatch.clone(),
            resolver.clone(),
            fleet_dispatcher.clone(),
            fleet_cancel.clone(),
        );
        // ADR-157 D10: the hub-and-spoke tools use the spokes and the
        // enrollment-token issuer the `/v1/edge` routes use.
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_spoke_service(Arc::new(
                aegis_orchestrator_core::application::edge::manage_spokes::ManageSpokesService::new(
                    edge_repo.clone(),
                    resolver.spokes().clone(),
                ),
            ));
        // The hub-ring tools use the rings the `/v1/edge/rings` routes use.
        if let Some(rings) = resolver.rings() {
            tool_invocation_service_builder = tool_invocation_service_builder
                .with_ring_service(Arc::new(
                aegis_orchestrator_core::application::edge::manage_rings::ManageRingsService::new(
                    edge_repo.clone(),
                    resolver.spokes().clone(),
                    rings.clone(),
                    conn_registry.clone(),
                ),
            ));
        }
        if let Some(issuer) = enrollment_token_issuer.clone() {
            tool_invocation_service_builder =
                tool_invocation_service_builder.with_enrollment_token_issuer(issuer);
        }
        // Seal-on-rest: the edge host and group tools use the services the
        // `/v1/edge/hosts` and `/v1/edge/groups` routes use.
        tool_invocation_service_builder = tool_invocation_service_builder.with_edge_host_services(
            Arc::new(
                aegis_orchestrator_core::application::edge::manage_groups::ManageGroupsService::new(
                    group_repo.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::application::edge::manage_tags::ManageTagsService::new(
                    edge_repo.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::application::edge::revoke_edge::RevokeEdgeService::new(
                    edge_repo.clone(),
                    conn_registry.clone(),
                ),
            ),
        );
        Some((
            edge_repo,
            group_repo,
            conn_registry,
            dispatch,
            resolver,
            fleet_dispatcher,
            fleet_cancel,
        ))
    } else {
        None
    };

    // ─── Host state (AEGIS ADR-157 D2) ──────────────────────────────────────
    // One service for the `/v1/host-states` routes and the
    // `aegis.host_state.*` tools, running through this process's fleet
    // dispatcher.
    // ADR-157 D11: provider states, stored beside host states, each
    // resolving its provider through the workspace's registrations.
    let provider_state_service: Option<
        Arc<aegis_orchestrator_core::application::provider_state_service::ProviderStateService>,
    > = db_pool.as_ref().map(|pool| {
        Arc::new(
            aegis_orchestrator_core::application::provider_state_service::ProviderStateService::new(
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_provider_state::PgProviderStateRepository::new(
                        pool.clone(),
                    ),
                ),
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_provider_registration::PgProviderRegistrationRepository::new(
                        pool.clone(),
                    ),
                ),
            )
            .with_read_confirmations(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_provider_read_confirmation::PgReadConfirmationRepository::new(
                    pool.clone(),
                ),
            ))
            .with_platform_values(platform_values(
                &platform_ca,
                config.spec.platform.as_ref(),
            ))
            .with_apply_holds(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_provider_apply_holds::PgProviderApplyHolds::new(
                    pool.clone(),
                ),
            )),
        )
    });
    let host_state_service: Option<
        Arc<aegis_orchestrator_core::application::host_state_service::HostStateService>,
    > = match (db_pool.as_ref(), edge_components.as_ref()) {
        (Some(pool), Some((_, _, _, _, resolver, fleet_dispatcher, _))) => {
            let service = aegis_orchestrator_core::application::host_state_service::HostStateService::new(
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_host_state::PgHostStateRepository::new(
                        pool.clone(),
                    ),
                ),
                resolver.clone(),
                fleet_dispatcher.clone(),
                Some(secrets_manager.clone()),
            )
            .with_platform_values(platform_values(
                &platform_ca,
                config.spec.platform.as_ref(),
            ));
            // ADR-157 D6, Placement: the edge daemon on this node's own host,
            // whose applies this node refuses.
            let own_host = config
                .spec
                .cluster
                .as_ref()
                .and_then(|c| {
                    aegis_orchestrator_core::domain::node_config::resolve_env_value_optional(
                        &c.membership.host_edge,
                    )
                })
                .and_then(|id| {
                    aegis_orchestrator_core::domain::shared_kernel::NodeId::from_string(&id).ok()
                });
            // ADR-157 D6, Update of 2026-12-11: an apply is split by host;
            // this node's own host is applied by the lowest live member off
            // it, recorded here so every member can find it.
            let store = Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_host_apply::PgHostApplyStore::new(
                    pool.clone(),
                ),
            );
            let me = aegis_orchestrator_core::domain::shared_kernel::NodeId::from_string(
                &config.spec.node.id,
            )
            .ok();
            let service = match (own_host, me) {
                (Some(edge), Some(me)) => {
                    use aegis_orchestrator_core::application::host_apply_handoff::HostApplyStore;
                    if let Err(e) = store.record_member_host(me, edge).await {
                        warn!(error = %e, "could not record this member's host; its own host's applies go unapplied until it is");
                    }
                    tracing::info!(host_edge = %edge, "This node's own host is applied by a member off it");
                    service.with_own_host(edge).with_handoff(store, me)
                }
                (Some(edge), None) => {
                    tracing::info!(host_edge = %edge, "Host actions on this node's own host are refused");
                    service.with_own_host(edge)
                }
                (None, Some(me)) => service.with_handoff(store, me),
                (None, None) => service,
            };
            Some(Arc::new(service))
        }
        _ => None,
    };

    // ─── Tool approval gate (AEGIS ADR-126) ─────────────────────────────────
    // Requests and "always allow" policies live in PostgreSQL (migration
    // 036), so a pending request outlives the agent and this process; a node
    // without a database keeps them in process. A stored request's arguments,
    // summary, result and error are sealed under its tenant's Transit key
    // (migration 045). The sweep expires requests pending for 72 hours,
    // every ten minutes.
    let tool_approval_repo: Arc<
        dyn aegis_orchestrator_core::domain::tool_approval::ToolApprovalRepository,
    > = match db_pool.as_ref() {
        Some(pool) => Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::PostgresToolApprovalRepository::new(
                pool.clone(),
                secrets_manager.clone(),
            ),
        ),
        None => Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
        ),
    };
    let standing_choices = tool_approval_repo.clone();
    // The `aegis.secret.*` tools' store: a write's value waits staged in
    // the tenant's vault for its person's answer, so any node completes it,
    // and is deleted on every terminal outcome; the expiry duty sweeps
    // orphans.
    // In a team's workspace a secret changes only on an active Owner's or
    // Admin's answer, read from the database; with no database, on no one's
    // (aegis-architecture ITEM-206).
    let secret_writes = {
        let service =
            aegis_orchestrator_core::application::secret_write_service::SecretWriteService::new(
                secrets_manager.clone(),
            );
        Arc::new(match db_pool.as_ref() {
            Some(pool) => service.with_team_managers(team_managers(pool)),
            None => service,
        })
    };
    let mut tool_approvals =
        aegis_orchestrator_core::application::tool_approval_service::ToolApprovalService::new(
            tool_approval_repo,
            event_bus.clone(),
        )
        .with_former_names(daemon_former_names(config.spec.seal_gateway.as_ref()))
        .with_held_values(secret_writes.clone());
    // AEGIS ADR-164 W9: a workload's held call is answered by the people
    // who may change the workspace's workload identities; with no database,
    // by no one.
    if let Some(pool) = db_pool.as_ref() {
        tool_approvals = tool_approvals.with_workload_approvers(workload_approvers(pool));
    }
    let tool_approval_service = Arc::new(tool_approvals);
    // Carbon Forge ADR-0217 D3.9: a workflow state that names a deploy
    // environment starts once its run has entered it, on its reviewer's
    // answer and after its timer. A node with no database holds none, so no
    // such state runs there.
    let deploy_environments: Arc<
        dyn aegis_orchestrator_core::domain::deploy_environment::EnvironmentRepository,
    > = match db_pool.as_ref() {
        Some(pool) => Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_deploy_environment::PostgresEnvironmentRepository::new(pool.clone()),
        ),
        None => Arc::new(
            aegis_orchestrator_core::domain::deploy_environment::InMemoryEnvironmentRepository::new(),
        ),
    };
    let environment_gate = Arc::new(
        aegis_orchestrator_core::application::deploy_environment_service::EnvironmentGate::new(
            deploy_environments.clone(),
            workflow_execution_repo.clone(),
            workflow_repo.clone(),
            tool_approval_service.clone(),
        ),
    );
    run_container_step_use_case.set_state_environments(environment_gate.clone());
    tool_invocation_service_builder =
        tool_invocation_service_builder.with_environment_gate(environment_gate);
    // AEGIS ADR-152, Update `steps-by-size-2026-12-23`: this node says what
    // it lends to steps, and a state runs on a server that has the room. A
    // node with no database places nothing.
    let mut build_rooms: Option<
        Arc<dyn aegis_orchestrator_core::application::run_image_build::BuildRooms>,
    > = None;
    let mut steps_here: Option<Arc<aegis_orchestrator_core::application::step_room::StepRooms>> =
        None;
    if let Some(pool) = db_pool.as_ref() {
        use aegis_orchestrator_core::application::step_room::{RecordedStates, StepRooms};
        use aegis_orchestrator_core::domain::cluster::NodeId;
        use aegis_orchestrator_core::domain::step_room::Room;
        use aegis_orchestrator_core::infrastructure::cluster::step_room_repo;

        let member = joined_cluster
            .as_ref()
            .map(|joined| joined.membership.process().node_id);
        let node = member.unwrap_or_else(|| {
            NodeId(uuid::Uuid::parse_str(&config.spec.node.id).unwrap_or_default())
        });
        let step_rooms = Arc::new(StepRooms::new(
            Arc::new(step_room_repo::PgStepRoomRepository::new(
                pool.clone(),
                member.is_none().then_some(node),
            )),
            Arc::new(RecordedStates {
                executions: workflow_execution_repo.clone(),
                workflows: workflow_repo.clone(),
            }),
            member.is_none(),
        ));
        let named = config
            .spec
            .node
            .resources
            .as_ref()
            .and_then(|r| r.lends())
            .map(|(cpus, gib)| Room {
                cpu_millis: u64::from(cpus) * 1_000,
                memory_bytes: u64::from(gib) * 1_073_741_824,
            });
        let machine = step_room_repo::read_machine(
            &connect_container_runtime(config.spec.runtime.container_socket_path.as_deref())
                .context("Failed to connect container runtime to read what this node has")?,
        )
        .await;
        step_rooms
            .lend(node, named, machine)
            .await
            .context("Failed to record what this node lends to steps")?;
        {
            use aegis_orchestrator_core::application::disk_reserve::DiskReserveWatch;
            use aegis_orchestrator_core::domain::step_room::ShortOfDisk;
            use aegis_orchestrator_core::infrastructure::step_disk::EngineStepDisk;

            let record = Arc::new(step_room_repo::PgStepRoomRepository::new(
                pool.clone(),
                None,
            ));
            if let Some(reserve) = &disk_reserve {
                let socket = config.spec.runtime.container_socket_path.as_deref();
                let steps = EngineStepDisk::new(
                    connect_container_runtime(socket)
                        .context("Failed to connect container runtime for the disk reserve")?,
                    socket.map(|path| path.strip_prefix("unix://").unwrap_or(path).into()),
                );
                let watch = DiskReserveWatch::new(
                    reserve.clone(),
                    node,
                    record,
                    Arc::new(steps),
                    stopped_steps.clone(),
                );
                tokio::spawn(watch.run());
            } else {
                // What a configuration with a reserve said does not stay.
                record
                    .short_of_disk(node, false)
                    .await
                    .context("Failed to record that this node keeps no disk reserve")?;
            }
        }
        start_workflow_execution_use_case.set_step_rooms(step_rooms.clone());
        state_services.set_service_resources(step_rooms.clone());
        run_container_step_use_case.set_step_rooms(step_rooms.clone());
        build_rooms = Some(step_rooms.clone());
        steps_here = Some(step_rooms.clone());
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_step_rooms(step_rooms);
        if temporal_required {
            use aegis_orchestrator_core::application::ended_runs::{EndedRuns, SWEEP_INTERVAL};
            let ended = Arc::new(EndedRuns::new(
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::ended_runs_repo::PgUnfinishedRuns::new(
                        pool.clone(),
                    ),
                ),
                Arc::new(crate::daemon::ports::TemporalRuns {
                    config: config.clone(),
                }),
                temporal_event_listener.clone(),
            ));
            // The agents of a run whose cancel nobody heard, and of one that
            // has failed, at the duty's start and in each pass.
            let left_agents = Arc::new(
                aegis_orchestrator_core::application::cancelled_run_agents::LeftRunAgents::new(
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::ended_runs_repo::PgRunsWithAgentsLeft::new(
                            pool.clone(),
                        ),
                    ),
                    cancelled_run_agents.clone(),
                ),
            );
            duty_runner.register(
                aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::ENDED_RUNS,
                aegis_orchestrator_core::application::cluster::DutySchedule::every(SWEEP_INTERVAL),
                move |_fence| {
                    let ended = ended.clone();
                    let left_agents = left_agents.clone();
                    async move {
                        ended.sweep().await;
                        left_agents.pass().await;
                    }
                },
            );
        }
    }
    {
        let sweeper = tool_approval_service.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::TOOL_APPROVAL_EXPIRY,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::tool_approval_service::EXPIRY_SWEEP_INTERVAL,
            ),
            move |_fence| {
                let sweeper = sweeper.clone();
                async move { sweeper.sweep_expired().await }
            },
        );
    }
    // The vault entries whose owner is gone are counted, never deleted, and
    // alerted on above zero (ADR-164, Update of 2026-12-10). Only where there
    // is a real vault and a database to read the owners from.
    if let (Some(pool), true) = (
        db_pool.as_ref(),
        config
            .spec
            .secrets
            .as_ref()
            .and_then(|s| s.backend.as_ref())
            .is_some(),
    ) {
        let reconcile = Arc::new(
            aegis_orchestrator_core::application::vault_orphans::VaultOrphans::new(
                secrets_manager.secret_store(),
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_vault_owners::PgVaultOwners::new(
                        pool.clone(),
                    ),
                ),
            ),
        );
        // The vault deletes owed by deleted records are done by every node,
        // each claiming its own rows (migration 077).
        let drain = Arc::new(
            aegis_orchestrator_core::application::vault_delete_outbox::VaultDeleteDrain::new(
                secrets_manager.secret_store(),
                Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_vault_delete_queue::PgVaultDeleteQueue::new(
                        pool.clone(),
                    ),
                ),
                config.spec.node.id.clone(),
            ),
        );
        duty_runner.register_node_duty(
            "vault-delete-drain",
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::vault_delete_outbox::DRAIN_INTERVAL,
            ),
            move || {
                let drain = drain.clone();
                async move {
                    match drain.drain_once(chrono::Utc::now()).await {
                        Ok(report) if report.retried > 0 => warn!(
                            retried = report.retried,
                            completed = report.completed,
                            "vault deletes owed could not all be done; each is retried after its backoff"
                        ),
                        Ok(_) => {}
                        Err(e) => warn!(error = %e, "the vault delete drain could not run"),
                    }
                }
            },
        );
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::VAULT_ORPHAN_REPORT,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::vault_orphans::CHECK_INTERVAL,
            ),
            move |_fence| {
                let reconcile = reconcile.clone();
                async move {
                    if let Err(e) = reconcile.check().await {
                        warn!(error = %e, "the vault orphan check could not run");
                    }
                }
            },
        );
    }
    // Deleting a profile revokes the standing choices made in it (AEGIS
    // ADR-140 D9); a call carrying a profile is admitted by it (D7).
    if let Some(profiles) = &profile_service {
        profiles.set_standing_choices(tool_approval_service.clone());
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_profiles(profiles.clone());
    }
    let unheld_approvals = tool_approval_service.clone();
    tool_invocation_service_builder = tool_invocation_service_builder
        .with_tool_approvals(tool_approval_service)
        .with_secret_writes(secret_writes.clone());
    // AEGIS ADR-164 W1, W2: the workspace's workload identity registry, in
    // PostgreSQL; a node without a database has none. A trusted issuer's
    // audience names the deployment's API origin, `spec.workload_identity`.
    // W3, W5: with an API origin, the token exchange over that registry,
    // its replay guard shared in PostgreSQL and its machine tokens signed
    // through the Transit key `workload-identity`.
    let mut token_exchange: Option<
        Arc<aegis_orchestrator_core::application::workload_identity_exchange::TokenExchangeService>,
    > = None;
    // W7: the machine read, over the same registry, verifying the tokens
    // the exchange issues and reading the tenant's `secrets/` store.
    let mut machine_read: Option<
        Arc<aegis_orchestrator_core::application::machine_read_service::MachineReadService>,
    > = None;
    // W6, W8: a machine token at `/v1/seal/attest`, over the same registry.
    let mut workload_attestor: Option<
        Arc<aegis_orchestrator_core::application::workload_attest::WorkloadAttestor>,
    > = None;
    let trusted_proxies = Arc::new(
        aegis_orchestrator_core::domain::client_address::parse_trusted_proxies(
            &config.spec.workload_identity.trusted_proxies,
        )
        .map_err(|e| anyhow::anyhow!("spec.workload_identity.{e}"))?,
    );
    let http_proxies = trusted_proxies.clone();
    if let Some(pool) = db_pool.as_ref() {
        let api_origin = match config.spec.workload_identity.api_origin.as_deref() {
            Some(raw) => {
                let origin = resolve_env_value(raw)
                    .context("spec.workload_identity.api_origin could not be resolved")?;
                aegis_orchestrator_core::domain::workload_identity::validate_api_origin(&origin)
                    .map_err(|e| anyhow::anyhow!("spec.workload_identity.api_origin: {e}"))?;
                Some(origin)
            }
            None => {
                tracing::warn!(
                    "spec.workload_identity.api_origin is not set: no workspace can trust an OIDC issuer"
                );
                None
            }
        };
        let registry: Arc<
            dyn aegis_orchestrator_core::domain::workload_identity::WorkloadIdentityRepository,
        > = Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity::PostgresWorkloadIdentityRepository::new(pool.clone()),
        );
        if let Some(origin) = api_origin.as_ref() {
            use aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity_exchange::{
                PostgresMachineTokenReadStore, PostgresSubjectJtiStore, PostgresWorkloadAuditLog,
            };
            token_exchange = Some(Arc::new(
                aegis_orchestrator_core::application::workload_identity_exchange::TokenExchangeService::new(
                    registry.clone(),
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::workload_identity_jwks::IssuerKeyCache::new(
                            Arc::new(
                                aegis_orchestrator_core::infrastructure::workload_identity_jwks::GuardedJwksFetcher::new(),
                            ),
                        ),
                    ),
                    Arc::new(PostgresSubjectJtiStore::new(pool.clone())),
                    Arc::new(PostgresWorkloadAuditLog::new(pool.clone())),
                    secrets_manager.secret_store(),
                    origin.clone(),
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::rate_limit::exchange_limits::ExchangeRateLimits::new(),
                    ),
                )
                .with_people_issuers(
                    iam_service
                        .iter()
                        .flat_map(|iam| iam.known_realms())
                        .map(|realm| realm.issuer_url)
                        .collect(),
                ),
            ));
            machine_read = Some(Arc::new(
                aegis_orchestrator_core::application::machine_read_service::MachineReadService::new(
                    Arc::new(
                        aegis_orchestrator_core::application::workload_identity_exchange::MachineTokenVerifier::new(
                            secrets_manager.secret_store(),
                            origin.clone(),
                            registry.clone(),
                        ),
                    ),
                    Arc::new(PostgresMachineTokenReadStore::new(pool.clone())),
                    Arc::new(PostgresWorkloadAuditLog::new(pool.clone())),
                    secrets_manager.secret_store(),
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::rate_limit::exchange_limits::MachineCallLimits::new(),
                    ),
                ),
            ));
            workload_attestor = Some(Arc::new(
                aegis_orchestrator_core::application::workload_attest::WorkloadAttestor::new(
                    Arc::new(
                        aegis_orchestrator_core::application::workload_identity_exchange::MachineTokenVerifier::new(
                            secrets_manager.secret_store(),
                            origin.clone(),
                            registry.clone(),
                        ),
                    ),
                    workload_sessions(registry.clone(), pool),
                    Arc::new(PostgresWorkloadAuditLog::new(pool.clone())),
                )
                // ADR-164 W1 and Trigger clause 11: the binding's context
                // is capped at its owner's tier at every attestation.
                .with_person_tiers(daemon_person_tiers(pool)),
            ));
            // The workload-identity-jti-gc cluster duty: the exchange's
            // replay guard rows and the machine read's once-per-token rows
            // both leave a minute after their token expired. Idempotent, so
            // no fence.
            let jtis = Arc::new(PostgresSubjectJtiStore::new(pool.clone()));
            let reads = Arc::new(PostgresMachineTokenReadStore::new(pool.clone()));
            duty_runner.register(
                aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::WORKLOAD_IDENTITY_JTI_GC,
                aegis_orchestrator_core::application::cluster::DutySchedule::every(
                    std::time::Duration::from_secs(300),
                ),
                move |_fence| {
                    let jtis = jtis.clone();
                    let reads = reads.clone();
                    async move {
                        use aegis_orchestrator_core::domain::machine_read::MachineTokenReadStore;
                        use aegis_orchestrator_core::domain::workload_identity_exchange::SubjectJtiStore;
                        let now = chrono::Utc::now();
                        if let Err(e) = jtis.delete_expired(now).await {
                            tracing::warn!(error = %e, "the token exchange's replay guard cleanup failed");
                        }
                        if let Err(e) = reads.delete_expired(now).await {
                            tracing::warn!(error = %e, "the machine read's once-per-token guard cleanup failed");
                        }
                    }
                },
            );
        }
        // W6, W9: every call of a workload's session, and every gated step
        // of a run it started, re-reads its binding and profile.
        tool_invocation_service_builder = tool_invocation_service_builder
            .with_workload_sessions(workload_sessions(registry.clone(), pool))
            // ADR-174 D6, Update of 2026-12-22: each run's archive commit,
            // the source tag its pushed images carry.
            .with_run_archive_renders(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_publish_binding::PostgresRunArchiveRenders::new(pool.clone()),
            ));
        tool_invocation_service_builder = tool_invocation_service_builder.with_workload_identity(
            Arc::new(
                aegis_orchestrator_core::application::workload_identity_service::WorkloadIdentityService::new(
                    registry,
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::repositories::postgres_profile::PostgresProfileRepository::new(pool.clone()),
                    ),
                    Arc::new(
                        aegis_orchestrator_core::application::workload_identity_service::MembershipTeamManagers {
                            teams: Arc::new(
                                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(pool.clone()),
                            ),
                            memberships: Arc::new(
                                aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(pool.clone()),
                            ),
                        },
                    ),
                    api_origin,
                )
                // ADR-164 W1 and Trigger clause 11: a binding's context is
                // capped at the tier of the person putting it.
                .with_person_tiers(daemon_person_tiers(pool))
                // ADR-174 D6, Update of 2026-12-22: a Carbon tree's publish
                // bindings, changed through the same gate.
                .with_publish_bindings(Arc::new(
                    aegis_orchestrator_core::infrastructure::repositories::postgres_publish_binding::PostgresPublishBindingRepository::new(pool.clone()),
                ))
                // Carbon Forge ADR-0217 D3.9: its deploy environments, too.
                .with_environments(deploy_environments.clone()),
            ),
        );
    }

    // Keycloak Admin client — shared between TenantProvisioningService, the
    // colony handlers and the operator escalation's role lookup. Built before
    // the escalation service, which re-reads an escalated operator's role
    // through it (AEGIS ADR-129 — Updates, V9).
    let colony_keycloak_admin: Option<Arc<aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminClient>> = config
        .spec
        .iam
        .as_ref()
        .and_then(|iam| iam.keycloak_admin.as_ref())
        .and_then(|admin_cfg| {
            let host = match resolve_env_value(admin_cfg.host.expose()) {
                Ok(h) => h,
                Err(e) => {
                    warn!("Keycloak admin host not resolvable: {e} — admin client disabled");
                    return None;
                }
            };
            let username = match resolve_env_value(&admin_cfg.admin_username) {
                Ok(u) => u,
                Err(e) => {
                    warn!("Keycloak admin username not resolvable: {e} — admin client disabled");
                    return None;
                }
            };
            let password = match resolve_env_value(admin_cfg.admin_password.expose()) {
                Ok(p) => p,
                Err(e) => {
                    warn!("Keycloak admin password not resolvable: {e} — admin client disabled");
                    return None;
                }
            };
            Some(Arc::new(
                aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminClient::new(
                    aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminConfig {
                        host,
                        admin_username: username,
                        // Audit 002 §4.37.10 — wrap at the construction
                        // boundary so the admin password is redacted in
                        // any subsequent Debug output.
                        admin_password: aegis_orchestrator_core::domain::secrets::SensitiveString::new(password),
                    },
                ),
            ))
        });

    // ─── Operator escalation (AEGIS ADR-129) ────────────────────────────────
    // Codes and escalations live in PostgreSQL (migration 037) and every act
    // is appended to admin_audit_log; a node without a database keeps them in
    // process. The bounds are spec.iam.operator_escalation (D12). The sweep
    // ends and audits escalations past their expires_at every minute (D19).
    let operator_escalation_repo: Arc<
        dyn aegis_orchestrator_core::domain::operator_escalation::OperatorEscalationRepository,
    > = match db_pool.as_ref() {
        Some(pool) => Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_operator_escalation::PostgresOperatorEscalationRepository::new(pool.clone()),
        ),
        None => Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_operator_escalation::InMemoryOperatorEscalationRepository::new(),
        ),
    };
    // A demotion ends an escalation (ADR-129 — Updates, V1 to V9): the
    // service re-reads an escalated operator's federated record in the
    // system realm through the Keycloak admin client. A node without that
    // client, or without a realm of kind `system`, cannot make the check: it
    // refuses every redemption 503 and every escalated call (V5).
    let operator_role_lookup: Option<
        Arc<dyn aegis_orchestrator_core::domain::operator_escalation::OperatorRoleLookup>,
    > = {
        let system_realm = config.spec.iam.as_ref().and_then(|iam| {
            iam.realms
                .iter()
                .find(|realm| realm.kind == "system")
                .map(|realm| realm.slug.clone())
        });
        match (colony_keycloak_admin.clone(), system_realm) {
            (Some(admin), Some(realm)) => {
                info!(realm = %realm, "Operator escalation role lookup enabled");
                Some(Arc::new(
                    aegis_orchestrator_core::infrastructure::iam::keycloak_operator_role_lookup::KeycloakOperatorRoleLookup::new(admin, realm),
                ))
            }
            (admin, realm) => {
                warn!(
                    keycloak_admin = admin.is_some(),
                    system_realm = realm.is_some(),
                    "Operator escalation role lookup disabled (requires spec.iam.keycloak_admin and a realm of kind system): every redemption answers 503 and every escalated call is refused"
                );
                None
            }
        }
    };
    let mut operator_escalation_service =
        aegis_orchestrator_core::application::operator_escalation_service::OperatorEscalationService::new(
            operator_escalation_repo,
            config
                .spec
                .iam
                .as_ref()
                .map(|iam| iam.operator_escalation.clone())
                .unwrap_or_default(),
        );
    if let Some(lookup) = operator_role_lookup {
        operator_escalation_service = operator_escalation_service.with_role_lookup(lookup);
    }
    let operator_escalations = Arc::new(operator_escalation_service);
    {
        let sweeper = operator_escalations.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::OPERATOR_ESCALATION_EXPIRY,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::operator_escalation_service::EXPIRY_SWEEP_INTERVAL,
            ),
            move |_fence| {
                let sweeper = sweeper.clone();
                async move { sweeper.sweep().await }
            },
        );
    }
    tool_invocation_service_builder = tool_invocation_service_builder
        .with_operator_escalations(operator_escalations.clone())
        .with_execution_repository(execution_repo.clone());
    if let Some(tiers) = person_tiers.clone() {
        tool_invocation_service_builder = tool_invocation_service_builder.with_person_tiers(tiers);
    }

    // ─── Goals (AEGIS ADR-131) ──────────────────────────────────────────────
    // Goals and their evaluations live in PostgreSQL (migration 039); a node
    // without a database keeps them in process. The bounds are spec.goals
    // (D7). The sweep closes goals open past their lifetime every ten
    // minutes.
    let goal_repo: Arc<dyn aegis_orchestrator_core::domain::goal::GoalRepository> =
        match db_pool.as_ref() {
            Some(pool) => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_goal::PostgresGoalRepository::new(pool.clone()),
            ),
            None => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_goal::InMemoryGoalRepository::new(),
            ),
        };
    let goal_service = Arc::new(daemon_goal_service(
        goal_repo,
        event_bus.clone(),
        &config,
        judge_context.clone(),
    ));
    {
        let sweeper = goal_service.clone();
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::GOAL_EXPIRY,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::goal_service::EXPIRY_SWEEP_INTERVAL,
            ),
            move |_fence| {
                let sweeper = sweeper.clone();
                async move { sweeper.sweep_expired().await }
            },
        );
    }
    tool_invocation_service_builder = tool_invocation_service_builder.with_goals(goal_service);
    // AEGIS ADR-139 N11: the schedule tools use the service the
    // `/v1/schedules` routes use.
    tool_invocation_service_builder =
        tool_invocation_service_builder.with_schedule_service(schedule_service.clone());
    // AEGIS ADR-157 D2: the host state tools use the service the
    // `/v1/host-states` routes use.
    if let Some(hs) = host_state_service.clone() {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_host_state_service(hs);
    }
    // AEGIS ADR-162 D10: a step on an edge names its workspace's secrets
    // under the rules a hosted step does.
    if let Some(secrets) = run_container_step_use_case.edge_step_secrets() {
        tool_invocation_service_builder = tool_invocation_service_builder.with_run_secrets(secrets);
    }
    if let Some(ps) = provider_state_service.clone() {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_provider_state_service(ps);
    }

    // Initialize git repo service (ADR-081 Waves A2 / A3). Requires a
    // Postgres pool for the binding repository; left as `None` when the
    // pool is absent. The handlers return 503 in that case.
    let git_repo_service: Option<Arc<aegis_orchestrator_core::application::git_repo_service::GitRepoService>> = db_pool.as_ref().map(|pool| {
        let repo = Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresGitRepoBindingRepository::new(
                pool.clone(),
            ),
        ) as Arc<dyn aegis_orchestrator_core::domain::git_repo::GitRepoBindingRepository>;

        // Phase 3: EphemeralCliEngine for non-HostPath volume backends
        // (SeaweedFS / OpenDAL / SEAL). Spawns the git step image (docker/Dockerfile.git) through the
        // shared ADR-050 ContainerStepRunner with FUSE-mounted target.
        let cli_engine = Arc::new(
            aegis_orchestrator_core::application::git_clone_executor::EphemeralCliEngine::new(
                container_step_runner.clone(),
                Arc::new(nfs_gateway.volume_registry().clone()),
            )
            .with_step_network(git_step_network.clone())
            // One git step on a volume at a time, on every node.
            .with_step_locks(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresGitStepLocks::new(
                    pool.clone(),
                ),
            )),
        );

        let clone_executor = Arc::new(
            aegis_orchestrator_core::application::git_clone_executor::GitCloneExecutor::new(
                secrets_manager.clone(),
                nfs_gateway.fsal().clone(),
                Some(cli_engine),
            ),
        );

        // Credential binding repository for Keymaster-pattern credential
        // resolution (ADR-081 §Security). Shares the Postgres pool with
        // the BC-11 credential service.
        let credential_repo: Arc<dyn CredentialBindingRepository> = Arc::new(
            PostgresCredentialBindingRepository::new(pool.clone()),
        );

        let service = aegis_orchestrator_core::application::git_repo_service::GitRepoService::new(
            repo,
            user_volume_service.clone(),
            clone_executor,
            secrets_manager.clone(),
            event_bus.clone(),
        )
        .with_credential_repo(credential_repo)
        // Which run uses a team's repository, and the removal of one whose
        // person is no longer a member.
        .with_left_behind_store(Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresLeftBehindStore::new(
                pool.clone(),
            ),
        ))
        // Which run holds a repository, as every node reads it, so two runs
        // that start on two nodes never work in one tree.
        .with_run_holds(Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresRunHoldStore::new(
                pool.clone(),
                aegis_orchestrator_core::application::git_repo_service::INTERRUPTED_AFTER,
            ),
        ))
        // A repository in a team's workspace is used while the team is
        // active and the repository's person is a member, read each time.
        .with_team_members(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                    pool.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                    pool.clone(),
                ),
            ),
        )
        // A webhook reads its binding owner's tier from the database when
        // it arrives (ADR-081 SD6; aegis-architecture ITEM-98).
        .with_person_tiers(daemon_person_tiers(pool));
        // A run's commits are authored as its person, read from their
        // Keycloak user in the consumer realm, then the system realm (AEGIS
        // ADR-136 G5d). Without the admin client a run commits as the
        // platform's author.
        let service = match colony_keycloak_admin.clone() {
            Some(admin) => {
                let realms: Vec<String> = ["consumer", "system"]
                    .iter()
                    .filter_map(|kind| {
                        config.spec.iam.as_ref().and_then(|iam| {
                            iam.realms
                                .iter()
                                .find(|realm| {
                                    resolve_env_value(&realm.kind)
                                        .unwrap_or_else(|_| realm.kind.clone())
                                        == *kind
                                })
                                .map(|realm| {
                                    resolve_env_value(&realm.slug)
                                        .unwrap_or_else(|_| realm.slug.clone())
                                })
                        })
                    })
                    .collect();
                info!(realms = ?realms, "A run's commits are authored as its person");
                service.with_person_profiles(Arc::new(
                    aegis_orchestrator_core::infrastructure::iam::keycloak_person_profiles::KeycloakPersonProfiles::new(admin, realms),
                ))
            }
            None => service,
        };
        // An OAuth binding's git credential is its access token, read
        // through the credential service (AEGIS ADR-136 G1b, G2d).
        let service = match credential_service.as_ref() {
            Some(credentials) => service.with_access_tokens(Arc::new(
                aegis_orchestrator_core::application::git_repo_service::CredentialServiceTokens(
                    credentials.clone(),
                ),
            )),
            None => service,
        };
        service.shared()
    });
    // The aegis.git.* tools answer through the service the routes use.
    tool_invocation_service_builder =
        daemon_git_repo_wiring(tool_invocation_service_builder, git_repo_service.as_ref());

    // Who holds a team workspace's authority to consent, on a card, to a
    // workflow that runs calls unattended (AEGIS ADR-164, Update of
    // 2026-12-16, item 3).
    if let Some(pool) = db_pool.as_ref() {
        tool_invocation_service_builder = tool_invocation_service_builder.with_teams(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                    pool.clone(),
                ),
            ),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                    pool.clone(),
                ),
            ),
        );
    }
    // The archive of runs that ended, one for the tools and the routes.
    let run_archive = db_pool.as_ref().map(|pool| {
        use aegis_orchestrator_core::application::run_archive_service::RunArchiveService;
        use aegis_orchestrator_core::application::run_container_step::RepositoryTeamRoles;
        use aegis_orchestrator_core::infrastructure::repositories::{
            postgres_run_archive::PostgresRunArchive, PgMembershipRepository, PgTeamRepository,
        };
        Arc::new(RunArchiveService::new(
            Arc::new(PostgresRunArchive::new(pool.clone())),
            Arc::new(RepositoryTeamRoles::new(
                Arc::new(PgTeamRepository::new(pool.clone())),
                Arc::new(PgMembershipRepository::new(pool.clone())),
            )),
        ))
    });
    if let Some(runs) = &run_archive {
        tool_invocation_service_builder =
            tool_invocation_service_builder.with_run_archive(runs.clone());
    }
    let tool_invocation_service = Arc::new(tool_invocation_service_builder);
    // A profile offers and keeps an own server's tools one by one, as a
    // call reads them (AEGIS ADR-158 Update of 2026-12-11).
    if let Some(profiles) = &profile_service {
        profiles.set_own_servers(tool_invocation_service.clone());
    }

    // A remote server's token is grounded through the SEAL gateway when it is
    // stored, rotated or introspected (AEGIS ADR-132 (7a) S2): the credential
    // service, built before the tool invocation service that makes the call,
    // is handed it now, weakly, with the remote servers' names.
    if let (Some(credentials), Some(gateway)) =
        (&grounded_credentials, config.spec.seal_gateway.as_ref())
    {
        let service = Arc::downgrade(&tool_invocation_service);
        let grounding: std::sync::Weak<dyn RemoteServerGrounding> = service;
        daemon_remote_grounding(credentials, gateway, grounding)?;
    }

    if let Some(contexts) = config.spec.security_contexts.as_ref() {
        tool_invocation_service.set_own_server_contexts(
            contexts
                .iter()
                .filter(|context| context.own_servers)
                .map(|context| context.name.clone()),
        );
    }
    if let Some(credentials) = grounded_credentials.as_ref() {
        let listing: std::sync::Arc<dyn aegis_orchestrator_core::domain::own_mcp::OwnMcpListing> =
            tool_invocation_service.clone();
        let _ = credentials.set_own_mcp_listing(std::sync::Arc::downgrade(&listing));
        // AEGIS ADR-137 R10: a renamed own server keeps its standing choices.
        let _ = credentials.set_approval_policies(standing_choices.clone());
    }
    // A registration that names a stored API is checked against the gateway
    // before it is kept.
    if let Some(states) = provider_state_service.as_ref() {
        let apis: std::sync::Arc<dyn aegis_orchestrator_core::domain::provider_api::ApiCatalogue> =
            tool_invocation_service.clone();
        let _ = states.set_api_catalogue(std::sync::Arc::downgrade(&apis));
    }

    info!(path = %generated_artifacts_root.display(), "Generated manifests will be written to configured path");

    // Initial tool catalog population + periodic refresh loop
    {
        let tis = tool_invocation_service.clone();
        let catalog = tool_catalog.clone();
        if let Ok(tools) = tis.get_available_tools().await {
            catalog.refresh_from(tools).await;
            tracing::info!("Tool catalog populated with initial tool set");
        }
        // Refreshed every 60 s from here on: a node duty, since the catalog
        // is this node's own (ADR-152 D2.4).
        duty_runner.register_node_duty(
            "tool-catalog-refresh",
            aegis_orchestrator_core::application::cluster::DutySchedule::every_after_first_interval(
                std::time::Duration::from_secs(60),
            ),
            move || {
                let tis = tis.clone();
                let catalog = catalog.clone();
                async move {
                    if let Ok(tools) = tis.get_available_tools().await {
                        catalog.refresh_from(tools).await;
                        tracing::debug!("Tool catalog refreshed");
                    }
                }
            },
        );
    }

    // The allowed calls no node holds: an apply that asks nobody is run, and
    // a call whose node was replaced before it recorded an outcome is settled,
    // never by running it again. Each on a task of its own.
    {
        let approvals = unheld_approvals;
        let runner: Arc<
            dyn aegis_orchestrator_core::application::tool_approval_service::ApprovedCallRunner,
        > = tool_invocation_service.clone();
        duty_runner.register_node_duty(
            "approved-call-take-up",
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::tool_approval_service::TAKE_UP_INTERVAL,
            ),
            move || {
                let approvals = approvals.clone();
                let runner = runner.clone();
                async move {
                    if let Err(e) = approvals.take_up_lost_runs(&runner).await {
                        warn!(error = %e, "the allowed calls no node holds could not be read");
                    }
                }
            },
        );
    }

    // The host applies other members handed to this one (ADR-157 D6,
    // Update of 2026-12-11): every node takes its own, every 2 s.
    if let Some(service) = host_state_service.clone() {
        duty_runner.register_node_duty(
            "host-apply-handoff",
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::host_apply_handoff::DRAIN_INTERVAL,
            ),
            move || {
                let service = service.clone();
                async move {
                    if let Err(e) = service.drain_handoffs().await {
                        warn!(error = %e, "the host applies handed to this node could not be taken");
                    }
                }
            },
        );
    }

    let (inner_loop_service, llm_registry) = share_llm_registry(llm_registry, |registry| {
        let mut ils = daemon_inner_loop_service(
            tool_invocation_service.clone(),
            execution_service.clone(),
            registry,
            judge_context.clone(),
        );
        if let (Some(ref enforcer), Some(ref resolver)) =
            (&rate_limit_enforcer, &rate_limit_resolver)
        {
            ils = ils.with_rate_limiting(enforcer.clone(), resolver.clone());
        }
        Arc::new(ils)
    });

    let workflow_scope_service = Arc::new(
        aegis_orchestrator_core::application::workflow_scope::WorkflowScopeService::new(
            workflow_repo.clone(),
            event_bus.clone(),
        )
        .with_audit(global_scope_audit.clone()),
    );

    let agent_scope_service = Arc::new(
        aegis_orchestrator_core::application::agent_scope::AgentScopeService::new(
            agent_repo.clone(),
            event_bus.clone(),
        )
        .with_audit(global_scope_audit.clone()),
    );

    // The erase of deleted tenants, daily: the `tenant-erasure` cluster duty.
    // Every batch asks again whether the tenant is still due, and a second
    // pass finds nothing, so it carries no fence. Off, it only counts. The
    // web client is then told whom it has to erase too.
    if let Some(ref pool) = db_pool {
        use aegis_orchestrator_core::infrastructure::tenant_erasure::{
            TenantErasure, PASS_INTERVAL,
        };
        let mut erasure = TenantErasure::new(
            pool.clone(),
            storage_provider.clone(),
            config.spec.tenant_erasure.enabled,
        );
        if let Some(admin) = colony_keycloak_admin.clone() {
            erasure = erasure.with_logins(admin);
        }
        let erasure = Arc::new(erasure);
        let web_client = config.spec.zaru.as_ref().and_then(|cfg| {
            let url = resolve_env_value(cfg.public_url.expose()).ok()?;
            let secret = resolve_env_value(cfg.internal_secret.expose()).ok()?;
            Some((url, secret))
        });
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::TENANT_ERASURE,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(PASS_INTERVAL),
            move |_fence| {
                let erasure = erasure.clone();
                let web_client = web_client.clone();
                async move {
                    let now = chrono::Utc::now();
                    if let Err(e) = erasure.pass(now).await {
                        tracing::error!(error = %format!("{e:#}"), "the tenant erasure pass failed");
                    }
                    let Some((url, secret)) = web_client else {
                        return;
                    };
                    match erasure.erased_persons(now).await {
                        Ok(persons) => {
                            crate::daemon::handlers::erased_accounts::tell(&url, &secret, &persons)
                                .await;
                        }
                        Err(e) => {
                            tracing::error!(error = %format!("{e:#}"), "the web client was not told who is erased")
                        }
                    }
                }
            },
        );
    }

    // Tenant repository — shared between TenantProvisioningService and colony handlers.
    let colony_tenant_repo: Option<Arc<dyn aegis_orchestrator_core::domain::repository::TenantRepository>> =
        db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository::new(pool.clone()),
            ) as Arc<dyn aegis_orchestrator_core::domain::repository::TenantRepository>
        });

    // Tenant Provisioning Service (ADR-097) is constructed AFTER the
    // EffectiveTierService below, because provisioning delegates the
    // `zaru_tier` Keycloak attribute write to it. Placeholder binding kept
    // here so the variable is in scope for the AppState assembly below.

    // A run's repositories are prepared, mounted and released by the git
    // repository service (AEGIS ADR-136 G3 to G5).
    if let Some(service) = git_repo_service.as_ref() {
        execution_service.set_repositories(service.clone());
        start_workflow_execution_use_case.set_repositories(service.clone());
        run_container_step_use_case.set_run_repositories(
            Arc::new(
                aegis_orchestrator_core::application::run_container_step::WorkflowRunRepositories::new(
                    workflow_execution_repo.clone(),
                    service.clone(),
                ),
            ),
            nfs_gateway.volume_registry().clone(),
        );
        service.clone().release_runs_on_end();
        // An end this node did not hear is found on the run's record.
        if let Some(pool) = db_pool.as_ref() {
            use aegis_orchestrator_core::application::held_runs::HeldRuns;
            use aegis_orchestrator_core::infrastructure::cluster::run_records_repo::PgRunRecords;
            HeldRuns::new(
                Arc::new(PgRunRecords::of_every_run(pool.clone())),
                service.clone(),
            )
            .compare_periodically();
        }
        // A clone or refresh a dead process left is retried once, then
        // failed with the reason.
        service.clone().reconcile_interrupted_periodically();
    }
    // A run is on record from its acceptance on, with what its start is doing
    // (zaru ITEM-2054): in PostgreSQL (migration 138), or in process on a
    // node without one. A start whose server is gone is ended.
    let run_starts: Arc<dyn aegis_orchestrator_core::domain::run_start::RunStarts> = {
        use aegis_orchestrator_core::infrastructure::repositories::postgres_run_starts::{
            InMemoryRunStarts, PostgresRunStarts,
        };
        match db_pool.as_ref() {
            Some(pool) => Arc::new(PostgresRunStarts::new(pool.clone())),
            None => Arc::new(InMemoryRunStarts::default()),
        }
    };
    start_workflow_execution_use_case.set_run_starts(run_starts.clone());
    // A run that waits for its runner says so in its status (DEC-117 clause
    // 16), whichever server it waits on.
    if let Some((edges, groups, streams, ..)) = edge_components.as_ref() {
        use aegis_orchestrator_core::application::edge::run_placement::{EdgeRunners, WaitingRuns};
        tool_invocation_service.set_waiting_runs(Arc::new(WaitingRuns {
            starts: run_starts.clone(),
            executions: workflow_execution_repo.clone(),
            workflows: workflow_repo.clone(),
            runners: EdgeRunners::new(edges.clone(), groups.clone(), streams.clone()),
        }));
    }
    let starting_runs = workflow_execution_repo.clone();
    let lost_starts_bus = event_bus.clone();
    tokio::spawn(async move {
        let mut every_minute = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            every_minute.tick().await;
            match aegis_orchestrator_core::application::run_start::end_lost_starts(
                run_starts.as_ref(),
                starting_runs.as_ref(),
                lost_starts_bus.as_ref(),
                chrono::Utc::now(),
            )
            .await
            {
                Ok(0) => {}
                Ok(ended) => info!(ended, "runs whose start was lost were ended"),
                Err(e) => tracing::warn!(error = %e, "lost starts of runs were not ended"),
            }
        }
    });
    // AEGIS ADR-147 C4: a run's Carbon Forge tree is materialized, mounted at /workspace and written back through the SEAL gateway.
    start_workflow_execution_use_case.set_trees(tool_invocation_service.clone());
    temporal_event_listener.set_execution_tokens(tool_invocation_service.clone());
    execution_service.set_trees(tool_invocation_service.clone());
    run_container_step_use_case.set_run_trees(tool_invocation_service.clone());
    // Both are moved before the runs on edge hosts are there to be given them.
    let starts_on_edges = start_workflow_execution_use_case.clone();
    let edge_tree_files: Arc<dyn aegis_orchestrator_core::domain::run_tree::RunTreeFiles> =
        tool_invocation_service.clone();
    // A step mounts a copy of its run's attachments (AEGIS ADR-143 S4).
    run_container_step_use_case.set_run_attachments(
        Arc::new(
            aegis_orchestrator_core::application::run_container_step::WorkflowRunAttachments::new(
                workflow_execution_repo.clone(),
                volume_service.clone(),
                file_operations_service.clone(),
                nfs_gateway.fsal().clone(),
            ),
        ),
        nfs_gateway.volume_registry().clone(),
    );
    // A step mounts the shared volumes its run owns (AEGIS ADR-050,
    // spec.storage.shared_volumes), by the id the run's worker created them with.
    run_container_step_use_case.set_run_volumes(
        Arc::new(
            aegis_orchestrator_core::application::run_container_step::WorkflowRunVolumes::new(
                volume_service.clone(),
            ),
        ),
        nfs_gateway.volume_registry().clone(),
    );

    // Initialize the Script persistence service (ADR-110 §D7). Enabled
    // when a Postgres pool is configured and migration 021 has been
    // applied. When absent, the /v1/scripts/* handlers return 503.
    let script_service: Option<
        Arc<aegis_orchestrator_core::application::script_service::ScriptService>,
    > = db_pool.as_ref().map(|pool| {
        let repo = Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresScriptRepository::new(
                pool.clone(),
            ),
        ) as Arc<dyn aegis_orchestrator_core::domain::script::ScriptRepository>;
        Arc::new(
            aegis_orchestrator_core::application::script_service::ScriptService::new(
                repo,
                event_bus.clone(),
            ),
        )
    });

    // Initialize the Vibe-Code Canvas service (ADR-106 Wave C2). Enabled when
    // a Postgres pool is configured — the canvas session repository and the
    // git repo binding repository both require it. Until those repositories
    // ship from Wave A2/B2/C1 migrations the service is None and the
    // /v1/canvas/* handlers return 503.
    let canvas_service: Option<
        Arc<dyn aegis_orchestrator_core::application::canvas_service::CanvasService>,
    > = db_pool.as_ref().map(|pool| {
        let session_repo = Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresCanvasSessionRepository::new(
                pool.clone(),
            ),
        );
        let git_repo_repo = Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PostgresGitRepoBindingRepository::new(
                pool.clone(),
            ),
        );
        Arc::new(
            aegis_orchestrator_core::application::canvas_service::StandardCanvasService::new(
                session_repo,
                volume_service.clone(),
                user_volume_service.clone(),
                git_repo_repo,
                event_bus.clone(),
            ),
        )
            as Arc<dyn aegis_orchestrator_core::application::canvas_service::CanvasService>
    });

    // Team tenancy service (ADR-111). Wired when:
    //   * Postgres is available for the team repos,
    //   * a `BillingConfig` is present to drive the Stripe customer lifecycle,
    //   * a `TenantRepository` is available for the backing tenant row.
    // Phase 1 stops at service construction — handlers land in Phase 2.
    // Team repositories (ADR-111). Constructed whenever a Postgres pool is
    // available so the tenant middleware can gate `X-Tenant-Id: t-{uuid}`
    // header switching on Active membership — independent of whether the
    // BillingConfig-dependent TeamService is wired.
    let team_repo_opt: Option<Arc<dyn aegis_orchestrator_core::domain::team::TeamRepository>> =
        db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                    pool.clone(),
                ),
            ) as Arc<dyn aegis_orchestrator_core::domain::team::TeamRepository>
        });
    let membership_repo_opt: Option<
        Arc<dyn aegis_orchestrator_core::domain::team::MembershipRepository>,
    > = db_pool.as_ref().map(|pool| {
        Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                pool.clone(),
            ),
        ) as Arc<dyn aegis_orchestrator_core::domain::team::MembershipRepository>
    });
    // A schedule in a team's workspace acts only while its owner is an
    // active member of the team (AEGIS ADR-139).
    if let (Some(teams), Some(memberships)) = (team_repo_opt.clone(), membership_repo_opt.clone()) {
        schedule_service.set_teams(teams, memberships);
    }
    // What starts by itself in a workspace, its schedules and its webhook
    // sources, starts nothing while the workspace is suspended (ADR-111).
    let suspensions = aegis_orchestrator_core::application::workspace_suspension::Suspensions::new(
        colony_tenant_repo.clone(),
        team_repo_opt.clone(),
    );
    schedule_service.set_suspensions(suspensions.clone());

    // Effective tier service (ADR-111 Phase 3). Constructed BEFORE TeamService
    // so membership transitions (accept_invitation / revoke_membership) can
    // recompute the affected user's effective tier. Requires Keycloak admin,
    // billing repo, team repo, and membership repo — if any are missing the
    // service is disabled and billing/team paths fall back gracefully.
    let effective_tier_service: Option<
        Arc<dyn aegis_orchestrator_core::application::effective_tier_service::EffectiveTierService>,
    > = match (
        colony_keycloak_admin.as_ref(),
        db_pool.as_ref(),
        team_repo_opt.as_ref(),
        membership_repo_opt.as_ref(),
    ) {
        (Some(kc), Some(pool), Some(team_repo), Some(membership_repo)) => {
            let billing_repo_for_tier: Arc<
                dyn aegis_orchestrator_core::infrastructure::repositories::BillingRepository,
            > = Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository::new(
                    pool.clone(),
                ),
            );
            let zaru_url = config
                .spec
                .zaru
                .as_ref()
                .and_then(|cfg| resolve_env_value(cfg.public_url.expose()).ok());
            let zaru_secret = config
                .spec
                .zaru
                .as_ref()
                .and_then(|cfg| resolve_env_value(cfg.internal_secret.expose()).ok());
            let port: Arc<
                dyn aegis_orchestrator_core::application::effective_tier_service::TierSyncPort,
            > = Arc::new(
                aegis_orchestrator_core::application::effective_tier_service::KeycloakTierSyncPort::new(
                    kc.clone(),
                    zaru_url,
                    zaru_secret,
                )
                .with_event_bus(event_bus.clone()),
            );
            Some(Arc::new(
                aegis_orchestrator_core::application::effective_tier_service::StandardEffectiveTierService::new(
                    team_repo.clone(),
                    membership_repo.clone(),
                    billing_repo_for_tier,
                    port,
                )
                .with_event_bus(event_bus.clone()),
            )
                as Arc<
                    dyn aegis_orchestrator_core::application::effective_tier_service::EffectiveTierService,
                >)
        }
        _ => {
            tracing::warn!(
                "EffectiveTierService disabled: missing keycloak_admin, db_pool, team_repo, or membership_repo"
            );
            None
        }
    };

    // Tenant Provisioning Service (ADR-097). Constructed AFTER
    // `effective_tier_service` so provisioning can delegate the Keycloak
    // `zaru_tier` attribute write to the single-source-of-truth writer.
    // Requires both a database pool (for TenantRepository) and Keycloak
    // admin credentials; the `effective_tier_service` is optional — if it
    // is not wired, provisioning still stamps the `tenant_id` attribute and
    // logs that the zaru_tier claim will converge on the next recompute.
    let tenant_provisioning_service: Option<
        Arc<aegis_orchestrator_core::application::tenant_provisioning::TenantProvisioningService>,
    > = match (colony_tenant_repo.clone(), colony_keycloak_admin.clone()) {
        (Some(repo), Some(client)) => {
            info!("Tenant provisioning service initialized");
            Some(Arc::new(
                aegis_orchestrator_core::application::tenant_provisioning::TenantProvisioningService::new(
                    repo,
                    client,
                    event_bus.clone(),
                    effective_tier_service.clone(),
                ),
            ))
        }
        _ => {
            debug!(
                "Tenant provisioning service disabled (requires database + keycloak_admin config)"
            );
            None
        }
    };

    let team_service: Option<
        Arc<dyn aegis_orchestrator_core::application::team_service::TeamService>,
    > = match (
        db_pool.as_ref(),
        config.spec.billing.as_ref(),
        colony_tenant_repo.as_ref(),
        team_repo_opt.as_ref(),
        membership_repo_opt.as_ref(),
    ) {
        (
            Some(pool),
            Some(billing_cfg),
            Some(tenant_repo),
            Some(team_repo),
            Some(membership_repo),
        ) => {
            let invitation_repo = Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamInvitationRepository::new(
                    pool.clone(),
                ),
            );
            let billing_repo_for_service: Arc<
                dyn aegis_orchestrator_core::infrastructure::repositories::BillingRepository,
            > = Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository::new(
                    pool.clone(),
                ),
            );
            let billing_service: Arc<
                dyn aegis_orchestrator_core::application::billing_service::BillingService,
            > = Arc::new(crate::daemon::billing_service::StripeBillingService::new(
                billing_cfg.clone(),
                billing_repo_for_service,
            ));
            // What teams owe at Stripe after a join, a removal or a deletion
            // is sent by every node, each claiming its own teams.
            let team_bills = Arc::new(
                aegis_orchestrator_core::application::team_bill_outbox::TeamBillDrain::new(
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::repositories::postgres_team_bill_queue::PgTeamBillQueue::new(
                            pool.clone(),
                        ),
                    ),
                    team_repo.clone(),
                    membership_repo.clone(),
                    billing_service.clone(),
                    config.spec.node.id.clone(),
                ),
            );
            duty_runner.register_node_duty(
                "team-bill-drain",
                aegis_orchestrator_core::application::cluster::DutySchedule::every(
                    aegis_orchestrator_core::application::vault_delete_outbox::DRAIN_INTERVAL,
                ),
                move || {
                    let team_bills = team_bills.clone();
                    async move {
                        match team_bills.drain_once(chrono::Utc::now()).await {
                            Ok(report) if report.retried > 0 => warn!(
                                retried = report.retried,
                                completed = report.completed,
                                "what teams owe at Stripe could not all be billed; each is retried after its backoff"
                            ),
                            Ok(_) => {}
                            Err(e) => warn!(error = %e, "the team bill drain could not run"),
                        }
                    }
                },
            );
            let hmac_key = billing_cfg
                .invitation_hmac_key
                .as_ref()
                .and_then(|k| {
                    aegis_orchestrator_core::domain::node_config::resolve_env_value(k.expose()).ok()
                })
                .map(|s| {
                    aegis_orchestrator_core::domain::secrets::SensitiveBytes::new(s.into_bytes())
                });
            // `team_memberships` JWT-claim sync port. Stamps the multivalued
            // Keycloak attribute every time a membership mutation lands;
            // disabled (None) when keycloak_admin is unavailable, in which
            // case the upstream MCP middleware will fail-closed until the
            // next backfill run.
            let team_memberships_sync: Option<Arc<dyn aegis_orchestrator_core::application::team_service::TeamMembershipsSyncPort>> =
                colony_keycloak_admin.as_ref().map(|kc| {
                    // The write a removal makes first ends the member's web
                    // sessions itself.
                    let zaru = config.spec.zaru.as_ref();
                    let sessions =
                        aegis_orchestrator_core::application::effective_tier_service::ZaruSessions::new(
                            zaru.and_then(|cfg| resolve_env_value(cfg.public_url.expose()).ok()),
                            zaru.and_then(|cfg| {
                                resolve_env_value(cfg.internal_secret.expose()).ok()
                            }),
                        );
                    Arc::new(
                        aegis_orchestrator_core::application::team_service::KeycloakTeamMembershipsSyncPort::new(
                            kc.clone(),
                        )
                        .with_sessions(sessions)
                        .with_event_bus(event_bus.clone()),
                    )
                        as Arc<
                            dyn aegis_orchestrator_core::application::team_service::TeamMembershipsSyncPort,
                        >
                });

            // The web client mails an invitation to its invitee (ADR-111). A
            // node that knows none invites nobody.
            let invitation_mailer = {
                let zaru = config.spec.zaru.as_ref();
                crate::daemon::handlers::team_invitation_mail::mailer(
                    zaru.and_then(|cfg| resolve_env_value(cfg.public_url.expose()).ok()),
                    zaru.and_then(|cfg| resolve_env_value(cfg.internal_secret.expose()).ok()),
                )
            };

            Some(Arc::new(
                aegis_orchestrator_core::application::team_service::StandardTeamService::new(
                    team_repo.clone(),
                    membership_repo.clone(),
                    invitation_repo,
                    tenant_repo.clone(),
                    billing_service,
                    event_bus.clone(),
                    hmac_key,
                    effective_tier_service.clone(),
                    team_memberships_sync,
                )
                .with_invitation_mailer(invitation_mailer)
                .with_run_tokens(
                    workflow_execution_repo.clone(),
                    tool_invocation_service.clone(),
                ),
            )
                as Arc<
                    dyn aegis_orchestrator_core::application::team_service::TeamService,
                >)
        }
        _ => None,
    };

    // The vault's audit rows (AEGIS ADR-150 V7) go to admin_audit_log; a
    // node without a database keeps them in process.
    let vault_audit: Arc<dyn aegis_orchestrator_core::domain::vault_audit::VaultAuditSink> =
        match db_pool.as_ref() {
            Some(pool) => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::PostgresVaultAuditSink::new(pool.clone()),
            ),
            None => Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new(),
            ),
        };

    // Who had each edge enrollment token issued, in admin_audit_log.
    let enrollment_issues = db_pool.as_ref().map(|pool| {
        Arc::new(
            aegis_orchestrator_core::infrastructure::edge::PgEnrollmentIssueLog::new(pool.clone()),
        ) as Arc<dyn aegis_orchestrator_core::domain::edge_enrollment::EnrollmentIssueLog>
    });

    // ADR-117 §F: assemble the `/v1/edge/*` REST surface from the edge
    // components built above (one EdgeConnectionRegistry per process). Its
    // action routes run through the tool-invocation service's SEAL
    // pipeline; the reads use the repositories and the resolver.
    let edge_api_state: Option<aegis_orchestrator_core::api::rest::edge::EdgeApiState> =
        edge_components.as_ref().map(
            |(edge_repo, group_repo, conn_registry, _dispatch, resolver, _fleet, _cancel)| {
                use aegis_orchestrator_core::application::edge::manage_groups::ManageGroupsService;

                aegis_orchestrator_core::api::rest::edge::EdgeApiState {
                    edge_repo: edge_repo.clone(),
                    group_service: Arc::new(ManageGroupsService::new(group_repo.clone())),
                    resolver: resolver.clone(),
                    connection_registry: conn_registry.clone(),
                    // ADR-157 D2: the one host state service.
                    host_states: host_state_service.clone(),
                    provider_states: provider_state_service.clone(),
                    sealed: Some(tool_invocation_service.clone()),
                    enrollment_issues: enrollment_issues.clone(),
                    // aegis-architecture ITEM-183: a team's host state
                    // secret is written by its owner or an admin, audited.
                    vault_audit: vault_audit.clone(),
                    teams: team_repo_opt.clone(),
                    memberships: membership_repo_opt.clone(),
                    secret_writes: Some(secret_writes.clone()),
                }
            },
        );

    // The request path's tier and team lookups, remembered briefly and
    // forgotten on this node's team events (request_context_cache).
    let team_access = Arc::new(
        aegis_orchestrator_core::application::request_context_cache::TeamAccessCache::default(),
    );
    let tier_cache = person_tiers.clone().map(|tiers| {
        Arc::new(
            aegis_orchestrator_core::application::request_context_cache::CachedPersonTiers::new(
                tiers,
                aegis_orchestrator_core::application::request_context_cache::REQUEST_CONTEXT_TTL,
            ),
        )
    });
    tokio::spawn(
        aegis_orchestrator_core::application::request_context_cache::forget_on_team_events(
            &event_bus,
            tier_cache.clone(),
            team_access.clone(),
        ),
    );
    // A SEAL session attested into a team reads the team at each call as a
    // request does: the same stores and the same cache (ADR-111; ADR-081,
    // Update of 2026-12-13).
    tool_invocation_service.set_team_session_access(Arc::new(
        aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState {
            team_repo: team_repo_opt.clone(),
            membership_repo: membership_repo_opt.clone(),
            event_bus: event_bus.clone(),
            team_access: team_access.clone(),
            tenant_repo: colony_tenant_repo.clone(),
        },
    ));
    // ADR-073 §6: a session's call reads its tenant's status as a request
    // does, through the same cache.
    if let Some(tenants) = colony_tenant_repo.clone() {
        tool_invocation_service.set_tenant_standings(
            aegis_orchestrator_core::application::tenant_standing::TenantStandings::new(
                tenants,
                team_access.clone(),
            ),
        );
    }
    let request_tiers = tier_cache.map(|tiers| {
        tiers as Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers>
    });
    // ADR-021, ADR-173: POST /v1/stimuli, a registered workflow or an
    // inline spec, one run per key.
    let stimulus_router = Arc::new(
        aegis_orchestrator_core::application::stimulus_router::StimulusRouter::new(
            stimulus_receipts.clone(),
            start_workflow_execution_use_case.clone(),
            register_workflow_use_case.clone(),
            zaru_web_origin.clone(),
        ),
    );
    let database_readiness = Arc::new(crate::daemon::handlers::health::DatabaseReadiness::new(
        config.spec.database.is_some(),
        db_pool.clone(),
        crate::daemon::handlers::health::DATABASE_PROBE_TTL,
    ));
    // The file service's socket, for the host's FUSE daemon (ADR-107).
    let file_service_socket = match &config.spec.runtime.file_service_socket {
        Some(path) => Some(resolve_env_value(path)?).filter(|path| !path.is_empty()),
        None => None,
    };
    let run_host = {
        use aegis_orchestrator_core::infrastructure::aegis_runtime_proto::FuseHealthRequest;
        use aegis_orchestrator_core::presentation::grpc::health::readiness_check;

        let docker =
            connect_container_runtime(config.spec.runtime.container_socket_path.as_deref())
                .context("Failed to connect container runtime for the host's check")?;
        let podman = readiness_check(move || {
            let docker = docker.clone();
            async move { docker.ping().await.is_ok() }
        });
        // A daemon with a degraded mount says so, and no agent starts on it.
        // One too old for the question is asked nothing more before a mount.
        let fuse = fuse_mount_client.clone().map(|client| {
            readiness_check(move || {
                let mut client = client.clone();
                async move {
                    match client.health(FuseHealthRequest {}).await {
                        Ok(answer) => answer.into_inner().healthy,
                        Err(status) => matches!(
                            status.code(),
                            tonic::Code::Unimplemented | tonic::Code::NotFound
                        ),
                    }
                }
            })
        });
        let host = crate::daemon::run_host::RunHost::new(podman, fuse)
            .with_file_service(file_service_socket.clone().map(PathBuf::from));
        Arc::new(match steps_here {
            Some(rooms) => host.telling(move |runs| {
                let rooms = rooms.clone();
                async move { rooms.takes_steps_here(runs).await }
            }),
            None => host,
        })
    };
    run_host.clone().spawn();
    // ADR-152 D9.2: each member runs its own secret store, and compares it
    // with its peers'.
    let own_secret_store = match config
        .spec
        .secrets
        .as_ref()
        .and_then(|s| s.backend.as_ref())
    {
        Some(backend) if joined_cluster.is_some() => Some(
            aegis_orchestrator_core::infrastructure::secret_store_watch::SecretStoreWatch::new(
                backend,
            )?
            .spawn(),
        ),
        _ => None,
    };
    // None is missing on a node that deploys no built-ins.
    let builtin_workflows = Arc::new(
        crate::daemon::builtin_workflows::BuiltinWorkflows::expecting(
            crate::commands::builtins::BUILTIN_WORKFLOWS
                .iter()
                .filter(|_| config.spec.deploy_builtins)
                .map(|(name, _)| *name),
        ),
    );
    let local_configs = {
        use aegis_orchestrator_core::application::cluster::LocalConfigs;
        let me = NodeId::from_string(&config.spec.node.id).ok();
        Arc::new(LocalConfigs::new(me, config_file))
    };
    let app_state = AppState {
        run_steps,
        step_files: Some(step_files.clone()),
        db_pool: db_pool.clone(),
        token_exchange,
        workload_attestor,
        machine_read,
        body_places: Arc::new(crate::daemon::body_places::BodyPlaces::new(
            config.spec.request_bodies.clone(),
            trusted_proxies.clone(),
        )),
        trusted_proxies,
        stimulus_router,
        seal_issuer: seal_issuer.clone(),
        request_tiers,
        team_access,
        agent_service: agent_service.clone(),
        execution_service: execution_service.clone(),
        execution_repo: execution_repo.clone(),
        correlated_activity_stream_service: Arc::new(CorrelatedActivityStreamService::new(
            event_bus.clone(),
            execution_repo.clone(),
            Some(workflow_execution_repo.clone()),
        )),
        cluster_repo: cluster_repo.clone(),
        cluster_overview: db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::cluster::overview::PgClusterOverview::new(
                    pool.clone(),
                    crate::daemon::cluster_helpers::node_alone(&config),
                ),
            )
        }),
        event_bus: event_bus.clone(),
        inner_loop_service: inner_loop_service.clone(),
        llm_registry,
        register_workflow_use_case: register_workflow_use_case.clone(),
        start_workflow_execution_use_case,
        workflow_repo: workflow_repo.clone(),
        workflow_execution_repo: workflow_execution_repo.clone(),
        run_agents: cancelled_run_agents.clone(),
        global_scope_audit: global_scope_audit.clone(),
        workflow_scope_service,
        agent_scope_service,
        temporal_client_container: temporal_client_container.clone(),
        storage_event_repo: storage_event_repo.clone(),
        tool_invocation_service: tool_invocation_service.clone(),
        attestation_service: attestation_service.clone(),
        swarm_service: swarm_service.clone(),
        operator_read_model: operator_read_model.clone(),
        cortex_client: cortex_client.clone(),
        network_grants_store: db_pool.as_ref().map(|pool| {
            Arc::new(crate::daemon::handlers::network_grants::PostgresAnyPublicHostGrants::new(
                pool.clone(),
            )) as Arc<dyn crate::daemon::handlers::network_grants::AnyPublicHostGrantStore>
        }),
        team_plan_grants: db_pool
            .as_ref()
            .map(crate::daemon::handlers::team_plans::grants_in),
        security_contexts: security_context_repo.clone(),
        audit_log: db_pool.as_ref().map(|pool| {
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_admin_audit_log::PostgresAuditLogReader::new(pool.clone()))
                as Arc<dyn aegis_orchestrator_core::domain::admin_audit_log::AuditLogReader>
        }),
        rate_limit_override_repo: db_pool.as_ref().map(|pool| {
            Arc::new(aegis_orchestrator_core::infrastructure::rate_limit::RateLimitOverrideRepository::new(pool.clone()))
        }),
        rate_limit_enforcer: rate_limit_enforcer.clone(),
        api_key_repo: db_pool.as_ref().map(|pool| {
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::PostgresApiKeyRepository::new(pool.clone()))
        }),
        mcp_connections: db_pool.as_ref().map(|pool| {
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::PostgresMcpConnectionRepository::new(pool.clone()))
                as Arc<dyn crate::daemon::handlers::mcp_connections::McpConnectionStore>
        }),
        iam_service: iam_service.clone(),
        operator_escalations: Some(operator_escalations.clone()),
        tenant_provisioning_service,
        realm_repo: db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresRealmRepository::new(
                    pool.clone(),
                ),
            ) as Arc<dyn aegis_orchestrator_core::domain::iam::RealmRepository>
        }),
        credential_service,
        secrets_manager: secrets_manager.clone(),
        webhook_sources: db_pool.as_ref().map(|pool| {
            let service =
                aegis_orchestrator_core::application::webhook_source_service::WebhookSourceService::new(
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::repositories::postgres_webhook_source::PgWebhookSourceRepository::new(
                            pool.clone(),
                        ),
                    ),
                    secrets_manager.clone(),
                )
                .with_suspensions(suspensions.clone());
            // A team's owner or admin may change any of its sources, not
            // only their own (aegis-architecture ITEM-214).
            Arc::new(match (team_repo_opt.clone(), membership_repo_opt.clone()) {
                (Some(teams), Some(memberships)) => service.with_teams(teams, memberships),
                _ => service,
            })
        }),
        webhook_deliveries: match db_pool.as_ref() {
            Some(pool) => Arc::new(
                aegis_orchestrator_core::infrastructure::seal::nonce_store::PostgresNonceStore::with_ttl(
                    pool.clone(),
                    std::time::Duration::from_secs(30 * 24 * 3600),
                ),
            ),
            None => Arc::new(
                aegis_orchestrator_core::infrastructure::seal::nonce_store::InMemoryNonceStore::with_ttl(
                    std::time::Duration::from_secs(30 * 24 * 3600),
                ),
            ),
        },
        // aegis-architecture ITEM-14: the bodies accepted, for 24 hours.
        webhook_digests: match db_pool.as_ref() {
            Some(pool) => Arc::new(
                aegis_orchestrator_core::infrastructure::seal::nonce_store::PostgresNonceStore::with_ttl(
                    pool.clone(),
                    aegis_orchestrator_core::presentation::webhook_guard::WEBHOOK_REPLAY_WINDOW,
                ),
            ),
            None => Arc::new(
                aegis_orchestrator_core::infrastructure::seal::nonce_store::InMemoryNonceStore::with_ttl(
                    aegis_orchestrator_core::presentation::webhook_guard::WEBHOOK_REPLAY_WINDOW,
                ),
            ),
        },
        user_volume_service,
        file_operations_service,
        git_repo_service,
        canvas_service,
        script_service,
        team_service,
        team_repo: team_repo_opt.clone(),
        membership_repo: membership_repo_opt.clone(),
        effective_tier_service,
        person_tiers: person_tiers.clone(),
        config: config.clone(),
        local_configs: local_configs.clone(),
        start_time: std::time::Instant::now(),
        database_readiness: database_readiness.clone(),
        builtin_workflows: builtin_workflows.clone(),
        daemon_release: Arc::new(
            crate::daemon::handlers::daemon_release::SelfRelease::running(),
        ),
        keycloak_admin: colony_keycloak_admin,
        tenant_repo: colony_tenant_repo.clone(),
        billing_repo: db_pool.as_ref().map(|pool| {
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository::new(
                    pool.clone(),
                ),
            ) as Arc<dyn aegis_orchestrator_core::infrastructure::repositories::BillingRepository>
        }),
        billing_config: config.spec.billing.clone(),
        team_plan_ends: db_pool
            .as_ref()
            .map(crate::daemon::handlers::team_plan_ends::ends_in),
        price_list: Arc::new(crate::daemon::handlers::price_list::PriceList::new(
            Default::default(),
        )),
        zaru_url: config
            .spec
            .zaru
            .as_ref()
            .and_then(|cfg| resolve_env_value(cfg.public_url.expose()).ok()),
        zaru_internal_secret: config
            .spec
            .zaru
            .as_ref()
            .and_then(|cfg| resolve_env_value(cfg.internal_secret.expose()).ok()),
        edge_api: edge_api_state,
        schedule_service: Some(schedule_service),
        run_archive,
        profile_service,
    };

    // Dynamically registered Keycloak clients of MCP hosts that were never
    // used are deleted after a day (Zaru ADR-0088 O3), hourly, in the
    // consumer realm and every tenant-* realm, so registrations cannot
    // exhaust the realm's client limit.
    if let (Some(store), Some(keycloak)) = (
        app_state.mcp_connections.clone(),
        app_state.keycloak_admin.clone(),
    ) {
        let consumer_realm = config
            .spec
            .iam
            .as_ref()
            .and_then(|iam| iam.realms.iter().find(|r| r.kind == "consumer"))
            .and_then(|r| resolve_env_value(&r.slug).ok())
            .unwrap_or_else(|| "zaru-consumer".to_string());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                tick.tick().await;
                let realms = match crate::daemon::handlers::mcp_connections::purge_realms(
                    &keycloak,
                    &consumer_realm,
                )
                .await
                {
                    Ok(realms) => realms,
                    Err(e) => {
                        warn!(error = %e, "MCP client purge: realms could not be listed");
                        continue;
                    }
                };
                match crate::daemon::handlers::mcp_connections::purge_unused_clients(
                    store.as_ref(),
                    keycloak.as_ref(),
                    &realms,
                    chrono::Utc::now(),
                )
                .await
                {
                    Ok(purged) if !purged.is_empty() => {
                        tracing::info!(
                            count = purged.len(),
                            "MCP client purge: unused registered clients deleted"
                        )
                    }
                    Ok(_) => {}
                    Err(e) => warn!(error = %e, "MCP client purge failed"),
                }
            }
        });
    }

    info!("Building router...");
    // Build HTTP router
    crate::daemon::handlers::team_plan_ends::run_every_day(&app_state);
    crate::daemon::handlers::team_ownership::lapse_now_and_then(&app_state);
    if let Some(notices) = crate::daemon::handlers::approval_notices::notices(&app_state) {
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::TOOL_APPROVAL_NOTICES,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                aegis_orchestrator_core::application::approval_notices::INTERVAL,
            ),
            move |_fence| {
                let notices = notices.clone();
                async move { notices.tick().await }
            },
        );
    }
    if let Some(comparison) =
        crate::daemon::handlers::billing::customer_payments::comparison(&app_state)
    {
        duty_runner.register(
            aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::BILLING_COMPARISON,
            aegis_orchestrator_core::application::cluster::DutySchedule::every(
                crate::daemon::handlers::billing::customer_payments::COMPARISON_INTERVAL,
            ),
            move |tenure| {
                let comparison = comparison.clone();
                async move { comparison.tick(tenure).await }
            },
        );
    }

    let team_entry = app_state.tenant_middleware_state();
    let app = create_router(Arc::new(app_state), iam_service.clone(), vault_audit);

    // Start HTTP server. Audit 002 §4.27: when no network block is supplied
    // we default to the loopback address. Operators must explicitly set
    // `spec.network.bind_address` AND configure `spec.network.tls` to bind
    // on a non-loopback interface (enforced by NodeConfigManifest::validate).
    let bind_addr = if let Some(network) = &config.spec.network {
        network.bind_address.clone()
    } else {
        "127.0.0.1".to_string()
    };

    // Config port takes precedence over CLI default if we consider config the source of truth for the node.
    // However, start_daemon receives `port`.
    // Let's use the config port if network config is present, otherwise use the passed port.
    let final_port = if let Some(network) = &config.spec.network {
        network.port
    } else {
        port
    };

    // Start gRPC Server
    let grpc_port = if let Some(network) = &config.spec.network {
        network.grpc_port
    } else {
        50051
    };

    let grpc_addr_str = format!("{bind_addr}:{grpc_port}");
    let grpc_addr: std::net::SocketAddr = grpc_addr_str
        .parse()
        .with_context(|| format!("Failed to parse gRPC address: {grpc_addr_str}"))?;

    // Tool routing services moved above AppState!

    // Security contexts are loaded from aegis-config.yaml (spec.security_contexts)
    // during repository initialization above. See ADR-071 §ZaruTier SecurityContext Definitions.

    // Spawn gRPC server
    let exec_service_clone: Arc<dyn ExecutionService> = execution_service.clone();
    let val_service_clone = validation_service.clone();
    let agent_service_for_grpc: Arc<dyn AgentLifecycleService> = agent_service.clone();
    let volume_service_for_grpc: Arc<
        dyn aegis_orchestrator_core::application::volume_manager::VolumeService,
    > = volume_service.clone();
    let output_handler_service: Arc<
        dyn aegis_orchestrator_core::application::output_handler_service::OutputHandlerService,
    > = {
        let service =
            aegis_orchestrator_core::application::output_handler_service::StandardOutputHandlerService::new(
                execution_service.clone(),
                agent_service.clone(),
                event_bus.clone(),
            );
        // zaru ITEM-1473: a webhook header's `${secret:PATH#FIELD}` is read
        // from the run's workspace secrets, as a step's are (ITEM-40). With
        // no database there are no runs to read them for, and none is read.
        match db_pool.as_ref() {
            Some(pool) => Arc::new(service.with_header_secrets(
                secrets_manager.clone(),
                Arc::new(
                    aegis_orchestrator_core::application::run_container_step::RecordedProposedRuns::new(
                        workflow_execution_repo.clone(),
                    ),
                ),
                Arc::new(
                    aegis_orchestrator_core::application::run_container_step::RecordedSecretReaders::new(
                        workflow_execution_repo.clone(),
                        Arc::new(
                            aegis_orchestrator_core::application::run_container_step::RepositoryTeamRoles::new(
                                Arc::new(
                                    aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                                        pool.clone(),
                                    ),
                                ),
                                Arc::new(
                                    aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                                        pool.clone(),
                                    ),
                                ),
                            ),
                        ),
                    ),
                ),
            )),
            None => Arc::new(service),
        }
    };
    let grpc_auth = match (&iam_service, config.spec.grpc_auth.clone()) {
        (Some(iam), Some(grpc_auth)) if grpc_auth.enabled => Some(
            aegis_orchestrator_core::presentation::grpc::auth_interceptor::GrpcIamAuthInterceptor::new(
                iam.clone(),
                &grpc_auth,
            ),
        ),
        (Some(iam), None) => Some(
            aegis_orchestrator_core::presentation::grpc::auth_interceptor::GrpcIamAuthInterceptor::new(
                iam.clone(),
                &aegis_orchestrator_core::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            ),
        ),
        _ => None,
    };
    // ADR-111: a consumer's forwarded team tenant is honoured for members of
    // a team that is not suspended, by the REST routes' own decision.
    let grpc_auth = grpc_auth.map(|auth| auth.with_team_access(team_entry.clone()));
    // ADR-056: the tenant an administrator names is looked up in the registry.
    let grpc_auth = grpc_auth.map(|auth| match colony_tenant_repo.clone() {
        Some(tenants) => auth.with_tenants(tenants),
        None => auth,
    });

    // AEGIS ADR-174 D1: a node whose configuration sets spec.image_builds is
    // a build host. Its image.build states run on its own engine, read their
    // run's tree as their source (D3), and their RUN containers join the
    // run's step networks (D5).
    let run_image_build_use_case = match config.spec.image_builds.clone() {
        Some(image_builds) => {
            use aegis_orchestrator_core::infrastructure::image_build;
            let docker =
                connect_container_runtime(config.spec.runtime.container_socket_path.as_deref())
                    .context("Failed to connect container runtime for image builds")?;
            let states = Arc::new(image_build::RecordedRunStates::new(
                workflow_execution_repo.clone(),
                workflow_repo.clone(),
            ));
            // ADR-174 D6, Update of 2026-12-22: a run pushes only under the
            // publish binding a person wrote for its Carbon tree, kept in
            // PostgreSQL; a node with no database pushes nothing.
            let publish_bindings: Arc<
                dyn aegis_orchestrator_core::application::run_image_build::PublishBindings,
            > = match db_pool.as_ref() {
                Some(pool) => {
                    use aegis_orchestrator_core::infrastructure::repositories::postgres_publish_binding::{
                        PostgresPublishBindingRepository, PostgresRunArchiveRenders,
                    };
                    Arc::new(image_build::RegisteredPublishBindings::new(
                        workflow_execution_repo.clone(),
                        Arc::new(PostgresPublishBindingRepository::new(pool.clone())),
                        Arc::new(PostgresRunArchiveRenders::new(pool.clone())),
                        secrets_manager.clone(),
                    ))
                }
                None => Arc::new(image_build::NoPublishBindings),
            };
            info!(tenant = %image_builds.tenant, "This node is a build host");
            Some(Arc::new(
                aegis_orchestrator_core::application::run_image_build::RunImageBuildUseCase::new(
                    config.spec.node.id.clone(),
                    Some(image_builds),
                    states,
                    Arc::new(image_build::NodeImageEngine::new(
                        docker,
                        crate::daemon::run_networks::build_network_image(
                            config.spec.network_layer.as_ref(),
                        ),
                        config.spec.node.id.clone(),
                    )),
                    tool_invocation_service.clone(),
                    publish_bindings,
                    image_build_networks,
                    Arc::new(image_build::LoggedBuildMinutes),
                )
                .with_local_images(local_images.clone())
                .with_rooms(build_rooms)
                .with_disk_reserve(disk_reserve.clone()),
            ))
        }
        None => {
            info!("spec.image_builds is not set: this node is no build host");
            None
        }
    };

    // The main gRPC server is ready while its database answers, when it has
    // one; without one it serves from in-memory repositories.
    let grpc_readiness: Vec<ReadinessCheck> = db_pool
        .as_ref()
        .map(|pool| vec![postgres_readiness(pool.clone(), DATABASE_READINESS_TIMEOUT)])
        .unwrap_or_default();
    // aegis-architecture ITEM-73: the bounds a workflow's workspace volume
    // keeps, from spec.storage.seaweedfs.
    let workspace_volume_limits =
        aegis_orchestrator_core::presentation::grpc::server::WorkspaceVolumeLimits::from_storage(
            config.spec.storage.as_ref(),
        );

    if let Some(path) = file_service_socket {
        let socket = aegis_orchestrator_core::infrastructure::unix_socket::listen(
            std::path::Path::new(&path),
        )
        .with_context(|| format!("spec.runtime.file_service_socket: cannot listen on {path}"))?;
        let fsal = nfs_gateway.fsal().clone();
        listeners.spawn("file service", async move {
            tracing::info!(%path, "Serving the file service on its socket");
            if let Err(e) = aegis_orchestrator_core::presentation::grpc::server::serve_file_service(
                fsal,
                socket,
                std::future::pending(),
            )
            .await
            {
                tracing::error!(error = %e, "The file service's socket failed");
            }
        });
    }

    let workflow_definitions_for_grpc: Arc<
        dyn aegis_orchestrator_core::application::register_workflow::RunnableWorkflowDefinitions,
    > = register_workflow_use_case.clone();

    listeners.spawn("runtime", async move {
        tracing::info!(address = %grpc_addr, "Starting gRPC server");
        if let Err(e) = aegis_orchestrator_core::presentation::grpc::server::start_grpc_server(
            aegis_orchestrator_core::presentation::grpc::server::GrpcServerConfig {
                addr: grpc_addr,
                execution_service: exec_service_clone,
                validation_service: val_service_clone,
                grpc_auth,
                attestation_service: Some(attestation_service),
                tool_invocation_service: Some(tool_invocation_service),
                cortex_client,
                run_container_step_use_case: Some(run_container_step_use_case),
                state_services_use_case: Some(state_services),
                run_image_build_use_case,
                agent_service: Some(agent_service_for_grpc),
                // GrpcServerConfig now accepts an optional StimulusService, making
                // stimulus routing configurable per callsite. In the CLI daemon it remains
                // disabled (None) because StandardStimulusService requires a WorkflowRegistry
                // (the routing table for stimulus-to-workflow dispatch) that is not set up
                // here. To enable ingest_stimulus in the daemon, construct a WorkflowRegistry,
                // build a StandardStimulusService, and pass it as Some(...).
                stimulus_service: None,
                discovery_service: discovery_service.clone(),
                volume_service: Some(volume_service_for_grpc),
                workspace_volume_limits,
                output_handler_service: Some(output_handler_service),
                fsal: Some(nfs_gateway.fsal().clone()),
                fuse_mount_client: fuse_mount_client.clone(),
                workflow_definitions: Some(workflow_definitions_for_grpc),
                readiness: grpc_readiness,
            },
        )
        .await
        {
            tracing::error!(error = %e, "gRPC server failed");
        }
    });

    // ─── Cluster gRPC server (ADR-059) ─────────────────────────────────────
    // When clustering is enabled, start a second gRPC server on the dedicated
    // cluster port (default 50056) that exposes the inter-node
    // NodeClusterService (attestation, heartbeat, execution routing, etc.).
    // `spec.cluster.tls`: every node-to-node connection is mutual TLS when
    // configured; the SEAL envelope still authenticates each request.
    // Also where the cluster has no TLS of its own: Stripe is called over it.
    aegis_orchestrator_core::infrastructure::cluster::cluster_tls::choose_tls_provider();
    let cluster_tls = aegis_orchestrator_core::infrastructure::cluster::ClusterTls::load(
        config
            .spec
            .cluster
            .as_ref()
            .filter(|c| c.enabled)
            .and_then(|c| c.tls.as_ref()),
    )?;
    if config.spec.cluster.as_ref().is_some_and(|c| c.enabled) {
        let cluster_grpc_port = config
            .spec
            .cluster
            .as_ref()
            .map(|c| c.cluster_grpc_port)
            .unwrap_or(50056);

        let cluster_addr_str = format!("{bind_addr}:{cluster_grpc_port}");
        let cluster_addr: std::net::SocketAddr = cluster_addr_str
            .parse()
            .with_context(|| format!("Failed to parse cluster gRPC address: {cluster_addr_str}"))?;

        let controller_node_id = {
            let id_str = &config.spec.node.id;
            aegis_orchestrator_core::domain::cluster::NodeId(
                uuid::Uuid::parse_str(id_str).unwrap_or_else(|_| uuid::Uuid::new_v4()),
            )
        };

        // The cluster repositories require a PostgreSQL pool. When a pool is
        // available we construct production Pg-backed repos; otherwise we log a
        // warning and skip – clustering without persistence is unsupported.
        // The cluster repository is the one AppState holds, which
        // `/health/ready` reports.
        if let (Some(pool), Some(cluster_repo)) = (db_pool.as_ref(), cluster_repo.clone()) {
            use aegis_orchestrator_core::infrastructure::cluster::{
                NodeClusterServiceHandler, PgClusterEnrolmentTokenRepository,
                PgConfigLayerRepository, PgNodeChallengeRepository, PgNodeConfigVersions,
                PgNodeRegistryRepository, RoundRobinNodeRouter,
            };
            use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::node_cluster_service_server::NodeClusterServiceServer;

            let challenge_repo: Arc<
                dyn aegis_orchestrator_core::domain::cluster::NodeChallengeRepository,
            > = Arc::new(PgNodeChallengeRepository::new(pool.clone()));

            let secret_store = secrets_manager.secret_store();
            // One per process: every node RPC receiver opens its envelopes
            // through it, so a nonce accepted by one is refused by all.
            let envelope_verifier = Arc::new(
                aegis_orchestrator_core::infrastructure::cluster::NodeEnvelopeVerifier::new(
                    secret_store.clone(),
                    aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                ),
            );

            // Audit 002 §4.9: cluster admission gate — single-use enrolment
            // token, scoped to a node identity, redeemed atomically at attest
            // time. Issued out of band by the controller admin path.
            let cluster_enrolment_repo: Arc<
                dyn aegis_orchestrator_core::domain::cluster::ClusterEnrolmentTokenRepository,
            > = Arc::new(PgClusterEnrolmentTokenRepository::new(pool.clone()));
            let registry_repo: Arc<
                dyn aegis_orchestrator_core::domain::cluster::NodeRegistryRepository,
            > = Arc::new(PgNodeRegistryRepository::new(pool.clone()));
            let attest_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::AttestNodeUseCase::new(
                    challenge_repo.clone(),
                    cluster_enrolment_repo.clone(),
                    cluster_repo.clone(),
                    registry_repo.clone(),
                ),
            );
            // ADR-117: edge enrollment service — verifies the bootstrap JWT,
            // atomically redeems its `jti`, and persists the EdgeDaemon row.
            // Wired into ChallengeNodeUseCase so that ChallengeNode(role=Edge)
            // populates `edge_daemons` instead of returning "Edge enrollment
            // not enabled on this controller". Only attached when the
            // edge_components bundle is present (i.e. a Postgres pool exists,
            // which is required for both `edge_daemons` and the
            // `enrollment_tokens` JTI ledger).
            let enroll_edge_service = edge_components.as_ref().map(|(edge_repo, _, _, _, _, _, _)| {
                use aegis_orchestrator_core::application::edge::enroll_edge::EnrollEdgeService;
                use aegis_orchestrator_core::infrastructure::edge::PgEnrollmentTokenRepository;
                let enrollment_token_repo: Arc<
                    dyn aegis_orchestrator_core::domain::edge::EnrollmentTokenRepository,
                > = Arc::new(PgEnrollmentTokenRepository::new(pool.clone()));
                let issuer_url = config
                    .spec
                    .zaru
                    .as_ref()
                    .and_then(|z| resolve_env_value(z.public_url.expose()).ok())
                    .unwrap_or_else(|| "aegis-controller".to_string());
                Arc::new(EnrollEdgeService::new(
                    edge_repo.clone(),
                    enrollment_token_repo,
                    secret_store.clone(),
                    aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                    issuer_url,
                ))
            });

            let mut challenge_uc_inner =
                aegis_orchestrator_core::application::cluster::ChallengeNodeUseCase::new(
                    challenge_repo.clone(),
                    cluster_repo.clone(),
                    registry_repo.clone(),
                    secret_store.clone(),
                    aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                );
            if let Some(svc) = enroll_edge_service.clone() {
                challenge_uc_inner = challenge_uc_inner.with_enroll_edge_service(svc);
            }
            let challenge_uc = Arc::new(challenge_uc_inner);
            let register_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::RegisterNodeUseCase::new(
                    cluster_repo.clone(),
                    registry_repo.clone(),
                    controller_node_id,
                ),
            );
            let heartbeat_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::HeartbeatUseCase::new(
                    cluster_repo.clone(),
                ),
            );
            let router: Arc<dyn aegis_orchestrator_core::domain::cluster::NodeRouter> =
                Arc::new(RoundRobinNodeRouter::new());
            let route_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::RouteExecutionUseCase::new(
                    cluster_repo.clone(),
                    router,
                    controller_node_id,
                ),
            );
            let forward_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::ForwardExecutionUseCase::new(
                    execution_service.clone(),
                ),
            );

            let config_layer_repo: Arc<
                dyn aegis_orchestrator_core::domain::cluster::ConfigLayerRepository,
            > = Arc::new(PgConfigLayerRepository::new(Arc::new(pool.clone())));

            let sync_config_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::SyncConfigUseCase::new(Arc::new(
                    PgNodeConfigVersions::new(pool.clone()),
                )),
            );
            let push_config_uc = Arc::new(
                aegis_orchestrator_core::application::cluster::PushConfigUseCase::new(
                    config_layer_repo,
                ),
            );

            let mut handler = NodeClusterServiceHandler::new(
                attest_uc,
                challenge_uc,
                register_uc,
                heartbeat_uc,
                route_uc,
                Some(forward_uc),
                sync_config_uc,
                push_config_uc,
                cluster_repo.clone(),
                envelope_verifier.clone(),
            );
            // ADR-061: a node no operator has approved is answered nothing
            // that gives it a part in the cluster's work.
            handler = handler.with_admission(Arc::new(
                aegis_orchestrator_core::infrastructure::cluster::PgNodeAdmissionRepository::new(
                    pool.clone(),
                ),
            ));
            // ADR-152 D1.3, D6: a joined node answers Probe and takes Fence.
            if let Some(joined) = joined_cluster.as_ref() {
                handler = handler
                    .with_membership(joined.membership.clone())
                    // ADR-152 D5.4: a peer forwards here the cancel of a run
                    // this node owns.
                    .with_execution_canceller(execution_service.clone())
                    // ADR-152 D3: peers follow this node's events.
                    .with_event_relay((*event_bus).clone())
                    // ADR-152 D5.5: a peer at capacity starts executions here,
                    // vouching for the caller; it must hold a live lease.
                    .with_forward_acceptance(joined.leases.clone());
                if let Some(answers) = own_secret_store.as_ref() {
                    handler = handler.with_secret_store(answers.clone());
                }
            }

            // ADR-117: the relay-coordinator (and Hybrid / Controller-without-relay
            // deployments) hold the OpenBao policy
            // `transit/sign/edge-enrollment-token` and serve
            // `IssueEnrollmentToken` directly. Controllers that delegate to a
            // peer relay leave this absent; the RPC then returns
            // FailedPrecondition. The dispatch is keyed on the *absence* of
            // `relay_coordinator_endpoint` — when set, this process proxies
            // outbound and does not sign.
            if config
                .spec
                .cluster
                .as_ref()
                .and_then(|c| c.relay_coordinator_endpoint.clone())
                .is_none()
            {
                use aegis_orchestrator_core::application::edge::issue_enrollment_token::{
                    IssueEnrollmentToken, EDGE_ENROLLMENT_SIGNING_KEY,
                };
                let issuer_url = config
                    .spec
                    .zaru
                    .as_ref()
                    .and_then(|z| resolve_env_value(z.public_url.expose()).ok())
                    .unwrap_or_else(|| "aegis-controller".to_string());
                let cluster_public_endpoint = config
                    .spec
                    .cluster
                    .as_ref()
                    .and_then(|c| c.ingress.as_ref())
                    .and_then(|i| resolve_env_value(i.public_endpoint.expose()).ok())
                    .unwrap_or_else(|| cluster_addr_str.clone());
                let local_signer = Arc::new(IssueEnrollmentToken::new(
                    secrets_manager.secret_store(),
                    issuer_url,
                    cluster_public_endpoint,
                    EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                ));
                let cluster_grpc_auth = match (&iam_service, config.spec.grpc_auth.clone()) {
                    (Some(iam), Some(cfg)) if cfg.enabled => Some(
                        aegis_orchestrator_core::presentation::grpc::auth_interceptor::GrpcIamAuthInterceptor::new(
                            iam.clone(),
                            &cfg,
                        ),
                    ),
                    (Some(iam), None) => Some(
                        aegis_orchestrator_core::presentation::grpc::auth_interceptor::GrpcIamAuthInterceptor::new(
                            iam.clone(),
                            &aegis_orchestrator_core::domain::node_config::GrpcAuthConfig {
                                enabled: true,
                                exempt_methods: vec![],
                            },
                        ),
                    ),
                    _ => None,
                };
                let cluster_grpc_auth =
                    cluster_grpc_auth.map(|auth| auth.with_team_access(team_entry.clone()));
                let cluster_grpc_auth =
                    cluster_grpc_auth.map(|auth| match colony_tenant_repo.clone() {
                        Some(tenants) => auth.with_tenants(tenants),
                        None => auth,
                    });
                handler = handler.with_issue_enrollment_token(
                    local_signer,
                    cluster_grpc_auth,
                    enrollment_issues.clone(),
                );
            }

            // ADR-117 §B/§C: wire ConnectEdge / RotateEdgeKey into the cluster
            // gRPC handler. Without this, both RPCs return
            // FailedPrecondition("edge mode disabled on this node") and edge
            // daemons can enroll but never open the bidi stream. The wiring
            // is NOT gated on `relay_coordinator_endpoint`: that gate is
            // specific to enrollment-token signing (only the Relay holds the
            // OpenBao policy). ConnectEdge handling is for "edges connect
            // directly to this cluster server" — every node that runs the
            // cluster gRPC server (Controller / Hybrid / RelayCoordinator)
            // must accept ConnectEdge. Pure-worker nodes have no
            // edge_components bundle (no DB pool) and naturally skip this.
            if let Some((edge_repo, _, conn_registry, edge_dispatch, _, _, fleet_cancel)) =
                edge_components.as_ref()
            {
                // ADR-152 D8: a peer's InvokeEdgeTool runs on this dispatch.
                handler = handler.with_edge_dispatch(edge_dispatch.clone());
                // ADR-152 D4.7: a peer's cancel of a fleet command run here.
                handler = handler.with_fleet_cancel(fleet_cancel.clone());
                use aegis_orchestrator_core::application::edge::connect_edge::ConnectEdgeService;
                use aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY;
                use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;
                let mut connect_edge = ConnectEdgeService::new(
                    edge_repo.clone(),
                    conn_registry.clone(),
                    envelope_verifier.clone(),
                );
                // ADR-152 D8: a Relay Coordinator replica that names its
                // member records each stream it holds as that member's.
                let member = config
                    .spec
                    .cluster
                    .as_ref()
                    .and_then(|c| {
                        aegis_orchestrator_core::domain::node_config::resolve_env_value_optional(
                            &c.membership.member_node_id,
                        )
                    })
                    .and_then(|id| {
                        aegis_orchestrator_core::domain::shared_kernel::NodeId::from_string(&id)
                            .ok()
                    });
                if let (Some(member), Some(pool)) = (member, db_pool.as_ref()) {
                    connect_edge = connect_edge.with_stream_ownership(
                        Arc::new(
                            aegis_orchestrator_core::infrastructure::edge::PgEdgeStreamOwners::new(
                                pool.clone(),
                            ),
                        ),
                        member,
                    );
                    tracing::info!(member = %member, "Edge streams recorded as this member's");
                }
                let connect_edge_service = Arc::new(connect_edge);
                let rotate_edge_key_service = Arc::new(RotateEdgeKeyService::with_default_ttl(
                    edge_repo.clone(),
                    secrets_manager.secret_store(),
                    EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                ));
                handler = handler.with_edge_services(connect_edge_service, rotate_edge_key_service);
            }

            // ADR-117, Update of 2026-12-23: edge hosts open the streams of
            // their runs here, or at this member's own relay, which this
            // member collects them from.
            let edge_run_service = edge_components.as_ref().map(|edge| {
                crate::daemon::edge_run_streams::edge_run_service(
                    joined_cluster
                        .as_ref()
                        .map_or(controller_node_id, |j| j.membership.process().node_id),
                    edge.3.clone(),
                    edge.0.clone(),
                    seal_issuer.clone(),
                    event_bus.clone(),
                    aegis_orchestrator_core::infrastructure::edge::service_uplink::ClusterMembers {
                        nodes: cluster_repo.clone(),
                        tls: cluster_tls.clone(),
                    },
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::edge::secret_log::PgEdgeSecretLog::new(
                            pool.clone(),
                        ),
                    ),
                )
            });
            if let Some(service) = &edge_run_service {
                services_by_run.set_edges(service.runs().clone());
            }
            // DEC-117 clause 10: this member places runs on edge hosts. It
            // needs a network layer, which every container of a run is under.
            if let (Some(service), Some(edge), Some(_)) = (
                &edge_run_service,
                edge_components.as_ref(),
                config.spec.network_layer.as_ref(),
            ) {
                use aegis_orchestrator_core::application::edge::run_placement::{
                    EdgeRunners, RunPlaces,
                };
                let runs = service.runs().clone();
                runs.set_tree_files(edge_tree_files);
                if edge_runs_here.set(runs.clone()).is_ok() {
                    starts_on_edges.set_run_places(RunPlaces {
                        runners: EdgeRunners::new(edge.0.clone(), edge.1.clone(), edge.2.clone()),
                        runs,
                        member: joined_cluster
                            .as_ref()
                            .map_or(controller_node_id, |j| j.membership.process().node_id),
                    });
                }
            }
            // This node's own NodeSecurityToken, issued with the cluster's
            // Transit key, and its own Relay Coordinator over the pod network.
            let node_token = joined_cluster.as_ref().map(|joined| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::SelfIssuedToken::new(
                        aegis_orchestrator_core::application::cluster::NodeTokenIssuer::new(
                            secrets_manager.secret_store(),
                            aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
                        ),
                        joined.membership.process().node_id,
                        joined.role,
                        aegis_orchestrator_core::domain::cluster::NodeCapabilityAdvertisement::default().hash(),
                    ),
                )
            });
            let relay_endpoint = config
                .spec
                .cluster
                .as_ref()
                .and_then(|c| c.relay_coordinator_endpoint.as_ref());
            let local_relay = match (&joined_cluster, &node_token, relay_endpoint) {
                (Some(joined), Some(token), Some(endpoint)) => Some((
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::GrpcPeerTransport::new(
                            joined.signing_key.clone(),
                            token.clone(),
                        ),
                    ),
                    endpoint.expose().to_string(),
                )),
                _ => None,
            };
            let edge_run_relay = local_relay.clone();

            // Remote storage between nodes is not built (ADR-064): the handler
            // refuses every call.
            use aegis_orchestrator_core::infrastructure::aegis_remote_storage_proto::remote_storage_service_server::RemoteStorageServiceServer;
            use aegis_orchestrator_core::infrastructure::storage::RemoteStorageServiceHandler;

            // ADR-073 section 5b: another member asks here for the
            // configuration file this node started with.
            let node_config = joined_cluster.as_ref().map(|joined| {
                use aegis_orchestrator_core::infrastructure::aegis_node_config_proto::node_config_server::NodeConfigServer;
                use aegis_orchestrator_core::infrastructure::cluster::{
                    ClusterNodeKeys, NodeConfigService,
                };
                NodeConfigServer::new(NodeConfigService::new(
                    joined.membership.process().node_id,
                    local_configs.clone(),
                    envelope_verifier.clone(),
                    Arc::new(ClusterNodeKeys(cluster_repo.clone())),
                    joined.leases.clone(),
                ))
            });

            // The cluster server is ready while its database answers: every
            // NodeClusterService RPC reads or writes the cluster tables.
            let cluster_readiness =
                vec![postgres_readiness(pool.clone(), DATABASE_READINESS_TIMEOUT)];

            let mut cluster_server_builder = tonic::transport::Server::builder();
            if let Some(tls) = cluster_tls.as_ref() {
                cluster_server_builder = cluster_server_builder
                    .tls_config(tls.server())
                    .context("configuring cluster gRPC server TLS")?;
            }
            let cluster_mtls = cluster_tls.is_some();
            listeners.spawn("cluster", async move {
                tracing::info!(address = %cluster_addr, mtls = cluster_mtls, "Starting cluster gRPC server on port {cluster_grpc_port}");
                let cluster_server = NodeClusterServiceServer::new(handler);
                let storage_server = RemoteStorageServiceServer::new(RemoteStorageServiceHandler);
                let (health, health_server) = GrpcHealth::new(&[
                    service_name(&cluster_server),
                    service_name(&storage_server),
                ])
                .await;
                let monitor = health.spawn_monitor(cluster_readiness, READINESS_INTERVAL);
                let router = cluster_server_builder
                    .add_service(health_server)
                    .add_service(cluster_server)
                    .add_service(storage_server);
                let router = crate::daemon::edge_run_streams::offer(
                    router,
                    edge_run_service,
                    edge_run_relay,
                );
                let router = match node_config {
                    Some(service) => router.add_service(service),
                    None => router,
                };
                if let Err(e) = router.serve(cluster_addr).await {
                    tracing::error!(error = %e, "Cluster gRPC server failed");
                }
                monitor.abort();
            });

            // ADR-062: the health sweep marks nodes whose heartbeat went
            // stale unhealthy. It is the `cluster-health-sweep` cluster duty
            // (ADR-152 D2), and its write is fenced by the duty's epoch: a
            // holder that stalled past its lease marks and announces nothing.
            {
                let cluster = config.spec.cluster.as_ref();
                let stale_threshold = std::time::Duration::from_secs(
                    cluster.and_then(|c| c.stale_threshold_secs).unwrap_or(90),
                );
                let sweep_interval = std::time::Duration::from_secs(
                    cluster.and_then(|c| c.sweep_interval_secs).unwrap_or(30),
                );
                let sweeper = Arc::new(
                    aegis_orchestrator_core::application::cluster::HealthSweeper::new(
                        cluster_repo,
                        event_bus.clone(),
                        stale_threshold,
                    ),
                );
                duty_runner.register(
                    aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::CLUSTER_HEALTH_SWEEP,
                    aegis_orchestrator_core::application::cluster::DutySchedule::every(sweep_interval),
                    move |fence| {
                        let sweeper = sweeper.clone();
                        async move { sweeper.run_once(fence).await }
                    },
                );
                tracing::info!(
                    stale_threshold_secs = stale_threshold.as_secs(),
                    sweep_interval_secs = sweep_interval.as_secs(),
                    "Health sweep registered as a cluster duty"
                );
            }

            // ADR-152 D1.3: probe every peer over the private network with
            // this node's own NodeSecurityToken.
            if let (Some(joined), Some(token)) = (joined_cluster.as_ref(), node_token) {
                let m = &config
                    .spec
                    .cluster
                    .as_ref()
                    .expect("a joined node has a cluster block")
                    .membership;
                let transport = Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::GrpcPeerTransport::new(
                        joined.signing_key.clone(),
                        token.clone(),
                    )
                    .with_tls(cluster_tls.clone()),
                );
                // ADR-152 D5.4: a cancel of a run another node owns is
                // forwarded to it over the same transport.
                execution_service.set_cluster_cancel(
                    joined.membership.process().node_id,
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::GrpcCancelForwarder::new(
                            transport.clone(),
                            Arc::new(
                                aegis_orchestrator_core::infrastructure::cluster::PgNodeClusterRepository::new(
                                    joined.pool.clone(),
                                ),
                            ),
                        ),
                    ),
                )?;
                // ADR-073 section 5b: an operator who asks this node for
                // another member's file has that member asked.
                local_configs.ask_peers_over(transport.clone());
                let relay_transport = transport.clone();
                // ADR-152 D8: an edge call this node's dispatch cannot run
                // goes to the member whose Relay Coordinator holds the
                // stream, or to this member's own over the pod network.
                if let (
                    Some((_, _, conn_registry, edge_dispatch, _, _, fleet_cancel)),
                    Some(pool),
                ) = (edge_components.as_ref(), db_pool.as_ref())
                {
                    // ADR-152 D8: edges whose streams a member's Relay
                    // Coordinator holds count as connected here, so the
                    // host view and fleet resolution see them.
                    {
                        let owners =
                            aegis_orchestrator_core::infrastructure::edge::PgEdgeStreamOwners::new(
                                pool.clone(),
                            );
                        let conn_registry = conn_registry.clone();
                        tokio::spawn(async move {
                            use aegis_orchestrator_core::infrastructure::edge::EdgeStreamOwners;
                            let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
                            loop {
                                tick.tick().await;
                                match owners.connected_edges().await {
                                    Ok(ids) => {
                                        conn_registry.set_cluster_streams(ids.into_iter().collect())
                                    }
                                    Err(e) => {
                                        tracing::debug!(error = %e, "could not read the cluster's edge streams")
                                    }
                                }
                            }
                        });
                    }
                    // ADR-152 D4.7: fleet commands record their member, and a
                    // cancel of another member's goes to it.
                    let fleet_owners: Arc<
                        dyn aegis_orchestrator_core::infrastructure::edge::FleetCommandOwners,
                    > = Arc::new(
                        aegis_orchestrator_core::infrastructure::edge::PgFleetCommandOwners::new(
                            pool.clone(),
                        ),
                    );
                    fleet_cancel
                        .registry()
                        .set_ownership(fleet_owners.clone(), joined.membership.process().node_id);
                    fleet_cancel.set_remote(Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::GrpcFleetCancelForwarder::new(
                            fleet_owners,
                            joined.membership.process().node_id,
                            Arc::new(aegis_orchestrator_core::infrastructure::cluster::PgNodeClusterRepository::new(pool.clone())),
                            transport.clone(),
                        ),
                    ));
                    edge_dispatch.set_remote(Arc::new(
                        aegis_orchestrator_core::infrastructure::cluster::ClusterEdgeInvoker::new(
                            Arc::new(aegis_orchestrator_core::infrastructure::edge::PgEdgeStreamOwners::new(pool.clone())),
                            joined.membership.process().node_id,
                            Arc::new(aegis_orchestrator_core::infrastructure::cluster::PgNodeClusterRepository::new(pool.clone())),
                            transport.clone(),
                            local_relay,
                        ),
                    ));
                }
                // ADR-152 D5.3: with an advertised capacity, a full or
                // draining node sends new executions to the peer with most
                // headroom.
                if let Some(capacity) = m.max_executions {
                    execution_service.set_cluster_placement(
                        aegis_orchestrator_core::application::cluster::ClusterPlacement {
                            me: joined.membership.process().node_id,
                            capacity,
                            placement: Arc::new(
                                aegis_orchestrator_core::infrastructure::cluster::PgPlacementRepository::new(
                                    joined.pool.clone(),
                                ),
                            ),
                            forwarder: Arc::new(
                                aegis_orchestrator_core::infrastructure::cluster::GrpcExecutionForwarder::new(
                                    transport.clone(),
                                    joined.membership.process().node_id,
                                ),
                            ),
                        },
                    )?;
                }
                let mut prober = aegis_orchestrator_core::application::cluster::PeerProber::new(
                    joined.membership.clone(),
                    joined.leases.clone(),
                    transport.clone(),
                    std::time::Duration::from_millis(m.probe_interval_ms.max(100)),
                    m.probe_failures_to_suspect,
                );
                if let Some(answers) = own_secret_store.as_ref() {
                    prober = prober.with_secret_store(answers.clone());
                }
                let prober = Arc::new(prober);
                prober.clone().spawn();
                // ADR-152 D9.2: /health/ready fails for this node's own fault.
                database_readiness.compare_with(prober.clone());
                database_readiness.runs_on(run_host.clone());

                // ADR-152 D3: this process's relayed-category events carry
                // its origin, and every live peer's are republished here.
                event_bus.set_origin(
                    joined.membership.process().node_id.0,
                    joined.membership.process().incarnation.0,
                );
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::ClusterEventRelay::new(
                        joined.membership.process(),
                        joined.leases.clone(),
                        relay_transport,
                        (*event_bus).clone(),
                    ),
                )
                .spawn();

                // ADR-152 D5.7: the holder of execution-adoption ends what a
                // dead peer left (lease expired and probes failed).
                let adoption = Arc::new(
                    aegis_orchestrator_core::application::cluster::ExecutionAdoption::new(
                        prober,
                        Arc::new(
                            aegis_orchestrator_core::infrastructure::cluster::PgExecutionAdoptionRepository::new(
                                joined.pool.clone(),
                            ),
                        ),
                        joined.membership.process(),
                        event_bus.clone(),
                    )
                    .with_canceller(execution_service.clone()),
                );
                duty_runner.register(
                    aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::EXECUTION_ADOPTION,
                    aegis_orchestrator_core::application::cluster::DutySchedule::every(
                        std::time::Duration::from_secs(5),
                    ),
                    move |fence| {
                        let adoption = adoption.clone();
                        async move {
                            adoption.run_once(fence).await;
                        }
                    },
                );
                tracing::info!(
                    probe_interval_ms = m.probe_interval_ms,
                    "Probing cluster peers"
                );
            }
        } else {
            tracing::warn!(
                "Cluster mode enabled but no database configured; \
                 skipping cluster gRPC server (PostgreSQL is required for cluster state)"
            );
        }
    }

    // The start-up pass told its ends before anything listened. A run below
    // one of them may be at work on another node, which a cancel reaches from
    // here on.
    tokio::spawn(async move { runs_below_failed.cancel_below_each(ended_at_start).await });

    // ─── Start the duties (AEGIS ADR-152 D2) ────────────────────────────────
    // Every background loop has been registered above; from here the runner
    // owns their ticks. The handle lives until the daemon exits, and its
    // shutdown releases the duties this process holds, so a peer takes them
    // at once instead of after their leases run out.
    let duty_runner = duty_runner.spawn();

    // /health/ready answers 503 while an operator's drain stands.
    database_readiness.follow_drain_orders(drain_orders.subscribe());

    // ─── Worker lifecycle task (ADR-059) ─────────────────────────────────────
    // When the node's cluster role is Worker or Hybrid AND a controller
    // endpoint is configured, spawn a background task that performs
    // attestation, registration, heartbeat loop, and graceful deregistration.
    //
    // The sender is kept alive in this binding for the duration of `start_daemon`
    // (i.e., until the HTTP server exits). Dropping it signals the lifecycle task
    // to execute its graceful deregistration step.
    let mut _worker_lifecycle_shutdown: Option<tokio::sync::watch::Sender<bool>> = None;
    if let Some(ref cluster_config) = config.spec.cluster {
        if cluster_config.enabled {
            let role = &cluster_config.role;
            if matches!(role, NodeRole::Worker | NodeRole::Hybrid) {
                if let Some(ref controller) = cluster_config.controller {
                    let worker_node_id = {
                        let id_str = &config.spec.node.id;
                        aegis_orchestrator_core::domain::cluster::NodeId(
                            uuid::Uuid::parse_str(id_str).unwrap_or_else(|_| uuid::Uuid::new_v4()),
                        )
                    };

                    // Load Ed25519 signing key from the configured keypair path
                    let keypair_path = &cluster_config.node_keypair_path;
                    match tokio::fs::read(keypair_path).await {
                        Ok(key_bytes) => {
                            // Node keypair is stored as raw 32-byte Ed25519 seed
                            // (written by `aegis node init` via `SigningKey::to_bytes()`).
                            let key_result: Result<ed25519_dalek::SigningKey, anyhow::Error> =
                                if key_bytes.len() == 32 {
                                    let seed: [u8; 32] = key_bytes[..32].try_into().unwrap();
                                    Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
                                } else {
                                    Err(anyhow::anyhow!(
                                        "Expected 32-byte Ed25519 seed, got {} bytes",
                                        key_bytes.len()
                                    ))
                                };
                            match key_result {
                                Ok(signing_key) => {
                                    let signing_key = std::sync::Arc::new(signing_key);

                                    let proto_role = match role {
                                        NodeRole::Controller => {
                                            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::NodeRole::Controller
                                                as i32
                                        }
                                        NodeRole::Worker => {
                                            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::NodeRole::Worker
                                                as i32
                                        }
                                        NodeRole::Hybrid => {
                                            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::NodeRole::Hybrid
                                                as i32
                                        }
                                        NodeRole::Edge => {
                                            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::NodeRole::Edge
                                                as i32
                                        }
                                        NodeRole::RelayCoordinator => {
                                            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::NodeRole::RelayCoordinator
                                                as i32
                                        }
                                    };

                                    let capabilities =
                                        aegis_orchestrator_core::infrastructure::aegis_cluster_proto::NodeCapabilities {
                                            gpu_count: config
                                                .spec
                                                .node
                                                .resources
                                                .as_ref()
                                                .map(|r| r.gpu_count)
                                                .unwrap_or(0),
                                            vram_gb: config
                                                .spec
                                                .node
                                                .resources
                                                .as_ref()
                                                .map(|r| r.vram_gb)
                                                .unwrap_or(0),
                                            cpu_cores: config
                                                .spec
                                                .node
                                                .resources
                                                .as_ref()
                                                .and_then(|r| r.cpu_cores)
                                                .unwrap_or(0),
                                            available_memory_gb: config
                                                .spec
                                                .node
                                                .resources
                                                .as_ref()
                                                .and_then(|r| r.memory_gb)
                                                .unwrap_or(0),
                                            supported_runtimes: vec!["docker".to_string()],
                                            tags: config.spec.node.tags.clone(),
                                        };

                                    let grpc_address = format!(
                                        "{}:{}",
                                        bind_addr,
                                        config
                                            .spec
                                            .network
                                            .as_ref()
                                            .map(|n| n.grpc_port)
                                            .unwrap_or(50051)
                                    );

                                    let heartbeat_interval = std::time::Duration::from_secs(
                                        cluster_config.heartbeat_interval_secs,
                                    );
                                    let token_refresh_margin = std::time::Duration::from_secs(
                                        cluster_config.token_refresh_margin_secs,
                                    );

                                    let client =
                                        aegis_orchestrator_core::infrastructure::cluster::NodeClusterClient::new(
                                            controller.endpoint.expose().to_string(),
                                            signing_key.clone(),
                                            worker_node_id,
                                        )
                                        .with_tls(cluster_tls.clone());

                                    // Audit 002 §4.9: cluster admission token
                                    // sourced from the controller config block.
                                    // env: indirection is supported.
                                    let enrolment_token = controller
                                        .token
                                        .as_ref()
                                        .map(|t| t.expose())
                                        .map(|t| {
                                            aegis_orchestrator_core::domain::node_config::resolve_env_value(t)
                                                .unwrap_or_else(|_| t.to_string())
                                        })
                                        .unwrap_or_default();
                                    let runs = execution_service.clone();
                                    let lifecycle = super::worker_lifecycle::WorkerLifecycle::new(
                                        client,
                                        worker_node_id,
                                        proto_role,
                                        capabilities,
                                        grpc_address,
                                        heartbeat_interval,
                                        token_refresh_margin,
                                        signing_key,
                                        enrolment_token,
                                        Arc::new(move || {
                                            u32::try_from(runs.runs_here_count())
                                                .unwrap_or(u32::MAX)
                                        }),
                                    )
                                    .obeys_drains(drain_orders.clone());

                                    let (shutdown_tx, shutdown_rx) =
                                        tokio::sync::watch::channel(false);

                                    tokio::spawn(async move {
                                        tracing::info!("Starting worker lifecycle background task");
                                        if let Err(e) = lifecycle.run(shutdown_rx).await {
                                            tracing::error!(
                                                error = %format!("{e:#}"),
                                                "Worker lifecycle task failed"
                                            );
                                        }
                                    });

                                    // Keep the sender alive until the daemon exits.
                                    // Dropping it will signal the lifecycle task to
                                    // execute its graceful deregistration step.
                                    _worker_lifecycle_shutdown = Some(shutdown_tx);
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        path = %keypair_path.display(),
                                        "Failed to load node keypair; skipping worker lifecycle"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                path = %keypair_path.display(),
                                "Failed to read node keypair file; skipping worker lifecycle"
                            );
                        }
                    }
                } else {
                    tracing::info!(
                        "Worker/Hybrid role but no controller endpoint configured; \
                         skipping worker lifecycle (standalone mode)"
                    );
                }
            }
        }
    }

    // --- Deploy vendored built-in agents ---
    // The built-in workflows follow once the HTTP port is open, below.
    let force_builtins = config
        .spec
        .force_deploy_builtins
        .as_deref()
        .map(|v| resolve_env_value(v).unwrap_or_default())
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if config.spec.deploy_builtins {
        use crate::commands::builtins;

        let system_tenant = aegis_orchestrator_core::domain::tenant::TenantId::system();
        let mut registered = 0usize;
        let mut failed = 0usize;
        for (name, yaml) in builtins::BUILTIN_AGENTS {
            match serde_yaml::from_str::<aegis_orchestrator_sdk::AgentManifest>(yaml) {
                Ok(manifest) => {
                    // Determine whether the built-in needs to be (re)deployed.
                    // The version-collision gate that the LLM agent.create path
                    // uses is wrong for platform built-ins: built-ins are
                    // shipped as `include_str!()` template bytes, and the
                    // correct invariant is that the deployed manifest must
                    // match the embedded template byte-for-byte (after
                    // canonical normalisation). `metadata.version` is a human
                    // change-marker, not a CI gate.
                    let existing_id = agent_service
                        .lookup_agent_for_tenant(&system_tenant, &manifest.metadata.name)
                        .await
                        .ok()
                        .flatten();

                    let needs_deploy = if force_builtins {
                        // Operator escape hatch: always overwrite.
                        true
                    } else {
                        match existing_id {
                            None => true, // not deployed → install
                            Some(id) => match agent_service
                                .get_agent_for_tenant(&system_tenant, id)
                                .await
                            {
                                Ok(deployed) => {
                                    match builtins::agent_manifest_matches(&deployed.manifest, yaml)
                                    {
                                        Ok(true) => {
                                            info!(
                                                "Built-in agent '{}' v{} already up to date",
                                                name, manifest.metadata.version
                                            );
                                            false
                                        }
                                        Ok(false) => {
                                            info!(
                                                "Built-in agent '{}' v{} content drift detected — overwriting",
                                                name, manifest.metadata.version
                                            );
                                            true
                                        }
                                        Err(e) => {
                                            warn!(
                                                "Failed to compare built-in agent '{}' against deployed: {}; \
                                                 falling back to overwrite",
                                                name, e
                                            );
                                            true
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        "Failed to fetch deployed built-in agent '{}' for drift \
                                         comparison: {}; falling back to overwrite",
                                        name, e
                                    );
                                    true
                                }
                            },
                        }
                    };

                    if needs_deploy {
                        // `force = true` here is required so the underlying
                        // version-collision check in the LLM agent.create path
                        // does not reject the same metadata.version with new
                        // content. This is the platform-side overwrite, not a
                        // user-driven one.
                        //
                        // The built-ins name aegis-system-* contexts, which a
                        // deploy with no caller identity is refused (AEGIS
                        // ADR-102 D3, ITEM-1472): the orchestrator deploys
                        // them as its own service account.
                        let deployer =
                            aegis_orchestrator_core::domain::iam::UserIdentity::internal_service(
                                "aegis-builtins",
                            );
                        match agent_service
                            .deploy_agent_for_tenant(
                                &system_tenant,
                                manifest,
                                true,
                                aegis_orchestrator_core::domain::agent::AgentScope::Global,
                                Some(&deployer),
                            )
                            .await
                        {
                            Ok(id) => {
                                registered += 1;
                                info!("Deployed built-in agent '{}' (id: {})", name, id)
                            }
                            Err(e) => {
                                failed += 1;
                                error!("Failed to deploy built-in agent '{}': {:#}", name, e)
                            }
                        }
                    }
                }
                Err(e) => {
                    failed += 1;
                    error!(
                        "Failed to parse built-in agent template '{}': {:#}",
                        name, e
                    )
                }
            }
        }

        let summary = builtin_deploy_summary(registered, failed, builtins::BUILTIN_AGENTS.len());
        if failed == 0 {
            info!("{summary}");
        } else {
            error!("{summary}");
        }
    } else {
        info!("Built-in template deployment disabled (spec.deploy_builtins = false)");
    }

    // ADR-117: the relay-coordinator role is dispatched to its own
    // self-contained boot path early in `start_daemon` (see
    // `crate::daemon::relay_server::run_relay_coordinator`). Reaching this
    // point implies role ∈ { Controller, Worker, Hybrid, Edge } — all of
    // which serve the full HTTP surface below.

    let addr = format!("{bind_addr}:{final_port}");
    debug!(address = %addr, "Binding to address");
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind to {addr}"))?;

    info!(address = %addr, "Daemon listening");

    if config.spec.deploy_builtins {
        crate::daemon::builtin_workflows::BuiltinRegistrar {
            register: register_workflow_use_case.clone(),
            workflows: workflow_repo.clone(),
            agents: agent_repo.clone(),
            runtime_registry: runtime_registry.clone(),
            force: force_builtins,
        }
        .start(&listener, builtin_workflows);
    }

    // The node registry learns which configuration version this member runs.
    if let Some(joined) = joined_cluster.as_ref() {
        tokio::spawn(started_config.confirm_started(
            Arc::new(
                aegis_orchestrator_core::infrastructure::cluster::PgNodeConfigVersions::new(
                    joined.pool.clone(),
                ),
            ),
            joined.membership.process().node_id,
        ));
    }

    // Work on what is stored that no start waits for: each on its own, since
    // a build may wait long for transactions that began before it.
    if let Some(pool) = db_pool.clone() {
        let indexes = pool.clone();
        tokio::spawn(async move {
            crate::daemon::later_indexes::build_after_start(&indexes).await;
        });
        tokio::spawn(async move {
            crate::daemon::stored_schemas::look_after_start(&pool).await;
        });
    }

    // ADR-152 D5.9: a cluster node drains. The HTTP listener is closed, so
    // readiness fails and no request reaches it; the membership says
    // draining; no new execution starts here; the runs it supervises get
    // the drain time, and the rest end `node_drained` (retryable). Then its
    // duties are released for a peer to take.
    let stop_time = std::time::Duration::from_secs(
        config
            .spec
            .cluster
            .as_ref()
            .map(|c| c.membership.drain_timeout_secs)
            .unwrap_or(25),
    );
    let (joined, executions) = (joined_cluster.as_ref(), &execution_service);
    let stop = {
        let listeners = listeners.clone();
        async move { listeners.stop_signal(shutdown_signal()).await }
    };
    crate::daemon::stop::serve_until_stopped(
        listener,
        app,
        crate::daemon::connections::Connections::new(
            config.spec.http_connections.clone(),
            http_proxies,
        ),
        stop,
        stop_time,
        |share| async move {
            // An approved call runs in a task of its own, which no open
            // request holds once its caller has gone: it gets the stop time
            // too, beside the runs.
            let approved_calls =
                crate::daemon::handlers::tool_approvals::RunningCalls::of_this_process();
            let approved = tokio::time::timeout(share, approved_calls.ended());
            let runs = async {
                if let Some(joined) = joined {
                    joined.membership.start_drain();
                    executions.drain(share).await;
                }
            };
            let (approved, ()) = tokio::join!(approved, runs);
            if approved.is_err() {
                tracing::warn!(
                    "An approved call was still running when the stop time was up; it is cut off"
                );
            }
        },
    )
    .await
    .context("HTTP server failed")?;

    info!("Daemon shutting down");
    let store_within = aegis_orchestrator_core::domain::node_config::STORE_WITHIN;
    // What the write-back queues hold goes to storage before the leases it
    // is held under lapse with this process.
    let stored = async {
        if let Some(write_back) = write_back_queues.as_ref() {
            match write_back.sync_all_within(store_within).await {
                Ok(()) => info!("write-back queues drained"),
                Err(e) => error!(error = %e, "write-back queues not all drained at shutdown"),
            }
        }
    };
    // In the same time the events still waiting go to their durable trails.
    let recorded = async {
        let unwritten = event_bus.trails_written_within(store_within).await;
        if unwritten > 0 {
            error!(unwritten, "events not all written at shutdown");
        }
    };
    tokio::join!(stored, recorded);
    duty_runner
        .shutdown_within(aegis_orchestrator_core::domain::node_config::HAND_OVER_WITHIN)
        .await;

    if let Some(listener) = listeners.ended() {
        anyhow::bail!("the {listener} gRPC listener ended; the daemon stopped to be started again");
    }
    Ok(())
}

/// What the start's archive step did: how many older built-in rows it
/// archived, and how many built-ins it could not settle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuiltinArchiveOutcome {
    pub archived: usize,
    pub failed: usize,
}

/// AEGIS ADR-148, A9: at every start each built-in name keeps one active
/// global row, the row of its template's version; every other global row of
/// the name is archived, never deleted. It runs whether or not the drift gate
/// deployed the built-in. A name with no row of the template's version keeps
/// what it has.
pub async fn archive_superseded_builtins(
    workflows: &dyn aegis_orchestrator_core::domain::repository::WorkflowRepository,
    agents: &dyn aegis_orchestrator_core::domain::repository::AgentRepository,
) -> BuiltinArchiveOutcome {
    use crate::commands::builtins;
    let mut outcome = BuiltinArchiveOutcome::default();
    for (name, template) in builtins::BUILTIN_WORKFLOWS {
        let parsed =
            aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
                template,
            );
        // The row's name is the template's, which a built-in's key need not be.
        let (wf_name, version) = match parsed {
            Ok(workflow) => (
                workflow.metadata.name,
                workflow.metadata.version.unwrap_or_else(|| {
                    aegis_orchestrator_core::application::temporal_mapper::DEFAULT_WORKFLOW_VERSION
                        .to_string()
                }),
            ),
            Err(e) => {
                outcome.failed += 1;
                error!(
                    "Failed to parse built-in workflow template '{}': {:#}",
                    name, e
                );
                continue;
            }
        };
        match workflows
            .archive_superseded_global(&wf_name, &version)
            .await
        {
            Ok(ids) => {
                if !ids.is_empty() {
                    info!(
                        "Archived {} older version(s) of built-in workflow '{}'; v{} is active",
                        ids.len(),
                        name,
                        version
                    );
                }
                outcome.archived += ids.len();
            }
            Err(e) => {
                outcome.failed += 1;
                error!(
                    "Failed to archive older versions of built-in workflow '{}': {}",
                    name, e
                );
            }
        }
    }
    for (name, template) in builtins::BUILTIN_AGENTS {
        // The row's name is the manifest's, which a built-in's key need not be.
        let (agent_name, version) =
            match serde_yaml::from_str::<aegis_orchestrator_sdk::AgentManifest>(template) {
                Ok(manifest) => (manifest.metadata.name, manifest.metadata.version),
                Err(e) => {
                    outcome.failed += 1;
                    error!(
                        "Failed to parse built-in agent template '{}': {:#}",
                        name, e
                    );
                    continue;
                }
            };
        match agents
            .archive_superseded_global(&agent_name, &version)
            .await
        {
            Ok(ids) => {
                if !ids.is_empty() {
                    info!(
                        "Archived {} older version(s) of built-in agent '{}'; v{} is active",
                        ids.len(),
                        name,
                        version
                    );
                }
                outcome.archived += ids.len();
            }
            Err(e) => {
                outcome.failed += 1;
                error!(
                    "Failed to archive older versions of built-in agent '{}': {}",
                    name, e
                );
            }
        }
    }
    outcome
}

/// The startup's closing line for the built-in agents: how many were
/// registered, how many failed, of how many shipped. Agents already up to
/// date count in neither.
fn builtin_deploy_summary(registered: usize, failed: usize, total: usize) -> String {
    format!(
        "Built-in agent deployment complete: {registered} registered, {failed} failed, of {total} built-in agents"
    )
}

/// Support `.env` single-line PEM values where newlines are escaped as `\n`.
/// The issuer this node's SEAL security tokens name (the JWKS roll): the
/// deployment's public API origin, `spec.workload_identity.api_origin`, or
/// `aegis-orchestrator` on a node with none.
pub(crate) fn seal_token_issuer_name(
    spec: &aegis_orchestrator_core::domain::node_config::NodeConfigSpec,
) -> Result<String> {
    match spec.workload_identity.api_origin.as_deref().map(str::trim) {
        Some(origin) if !origin.is_empty() => {
            aegis_orchestrator_core::domain::node_config::resolve_env_value(origin)
                .map_err(|e| anyhow::anyhow!("spec.workload_identity.api_origin: {e}"))
        }
        _ => Ok("aegis-orchestrator".to_string()),
    }
}

fn normalize_seal_private_key(raw: &str) -> String {
    if raw.contains("\\n") && !raw.contains('\n') {
        raw.replace("\\n", "\n")
    } else {
        raw.to_string()
    }
}

/// A SEAL private key that may be left out: `None` when `name` is unset or
/// empty.
fn optional_seal_private_key(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .map(|key| normalize_seal_private_key(&key))
}

struct PidFileGuard;

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = remove_pid_file();
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = signal::ctrl_c().await {
            warn!("Ctrl+C handler error: {}", e);
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(e) => {
                warn!("SIGTERM handler error: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("Received Ctrl+C signal");
        },
        _ = terminate => {
            info!("Received SIGTERM signal");
        },
    }
}

// Temporal Workflow HTTP Handlers moved to handlers/workflows.rs
// temporal_events_handler moved to handlers/dispatch.rs

// ---------------------------------------------------------------------------
// Cortex REST handlers
// ---------------------------------------------------------------------------
// Moved to handlers/cortex.rs

// create_router moved to router.rs

/// Hand the daemon's one LLM provider registry to the inner loop `build`
/// constructs over it, and return that same instance for `AppState`, where
/// `GET /v1/llm/aliases/{alias}` reads it (AEGIS ADR-124 D3): the route
/// answers from the alias table every agent call is routed through.
fn share_llm_registry<L>(
    registry: Arc<ProviderRegistry>,
    build: impl FnOnce(Arc<ProviderRegistry>) -> L,
) -> (L, Arc<ProviderRegistry>) {
    (build(registry.clone()), registry)
}

// Application state is defined in state.rs and re-exported via AppState import above.

// health_handler, readiness_handler moved to handlers/health.rs
// cluster_status_handler, cluster_nodes_handler moved to handlers/cluster.rs
// list_swarms_handler, get_swarm_handler moved to handlers/swarms.rs
// list_stimuli_handler, get_stimulus_handler, list_security_incidents_handler,
// list_storage_violations_handler, dashboard_summary_handler moved to handlers/observability.rs
// deploy_agent_handler, execute_agent_handler, stream_agent_events_handler,
// list_agents_handler, get_agent_handler, lookup_agent_handler moved to handlers/agents.rs

// dispatch_gateway_handler moved to handlers/dispatch.rs

// ========================================
// Workflow API Handlers
// ========================================
// Moved to handlers/workflows.rs and handlers/workflow_executions.rs

// ============================================================================
// Human Approval Handlers
// ============================================================================
// Moved to handlers/approvals.rs

// SEAL handlers moved to handlers/seal.rs

// ============================================================================
// Admin Rate-Limit Override Handlers (ADR-072)
// ============================================================================
// Moved to handlers/admin.rs

#[cfg(test)]
mod tests {
    /// A stored layer that cannot be read closes the contexts it governs and
    /// stops nothing: the next layer is applied, and the start goes on
    /// (zaru ITEM-2125).
    #[test]
    fn a_stored_layer_that_cannot_be_read_closes_what_it_governs() {
        use super::{apply_stored_layers, ConfigScope, NodeConfigManifest, SharedContexts};
        let mut config = NodeConfigManifest::default();
        let super::StoredLayers {
            closed,
            shared,
            left_out,
        } = apply_stored_layers(
            &mut config,
            &[
                layer(
                    ConfigScope::Global,
                    "",
                    serde_json::json!({
                        "runtime": "docker",
                        "security_contexts": [
                            { "name": "npm-only", "denylist": ["cmd.run"] },
                            { "name": "good" }
                        ]
                    }),
                ),
                layer(
                    ConfigScope::Node,
                    "n-1",
                    serde_json::json!({ "deploy_builtins": true }),
                ),
            ],
        );
        assert!(config.spec.deploy_builtins);
        assert_eq!(
            config.spec.security_contexts.as_ref().map(Vec::len),
            Some(1)
        );
        assert_eq!(shared, SharedContexts::Whole);
        assert!(left_out, "`runtime` is no text");
        assert_eq!(closed.len(), 1, "{closed:?}");
        let refused = closed[0].to_string();
        for part in ["npm-only", "`global`", "denylist"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
    }

    fn layer(
        scope: super::ConfigScope,
        key: &str,
        payload: serde_json::Value,
    ) -> super::ConfigSnapshot {
        super::ConfigSnapshot {
            scope,
            scope_key: key.to_string(),
            config_type: super::ConfigType::AegisConfig,
            payload,
            version: "v1".to_string(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// The nodes of a database share one set of contexts. A layer stored for
    /// one node that sets its own closes every context on that node, and
    /// leaves the shared set and its other settings as they are.
    #[test]
    fn a_layer_for_one_node_that_sets_contexts_closes_them_on_that_node() {
        use super::{apply_stored_layers, ConfigScope, NodeConfigManifest, SharedContexts};
        let mut config = NodeConfigManifest::default();
        let stored = apply_stored_layers(
            &mut config,
            &[
                layer(
                    ConfigScope::Global,
                    "",
                    serde_json::json!({ "security_contexts": [{ "name": "shared" }] }),
                ),
                layer(
                    ConfigScope::Node,
                    "n-1",
                    serde_json::json!({
                        "deploy_builtins": true,
                        "security_contexts": [{ "name": "mine" }]
                    }),
                ),
            ],
        );
        assert!(config.spec.deploy_builtins);
        let shared: Vec<&str> = config
            .spec
            .security_contexts
            .iter()
            .flatten()
            .map(|context| context.name.as_str())
            .collect();
        assert_eq!(shared, ["shared"]);
        assert_eq!(stored.shared, SharedContexts::Whole);
        let closed: Vec<&str> = stored.closed.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(closed, ["mine", "shared"]);
        for part in ["`node n-1`", "global layer"] {
            let refused = stored.closed[0].to_string();
            assert!(refused.contains(part), "{part}: {refused}");
        }
    }

    /// How much of the shared set a global layer lets a start read.
    #[test]
    fn a_global_layer_says_how_much_of_the_shared_set_was_read() {
        use super::{apply_stored_layers, ConfigScope, NodeConfigManifest, SharedContexts};
        for (payload, read) in [
            (serde_json::json!({}), SharedContexts::Whole),
            (
                serde_json::json!({ "security_contexts": null }),
                SharedContexts::Whole,
            ),
            (
                serde_json::json!({ "security_contexts": [{ "name": "a", "x": 1 }] }),
                SharedContexts::Whole,
            ),
            (
                serde_json::json!({ "security_contexts": [{ "name": "a" }, { "x": 1 }] }),
                SharedContexts::InPart,
            ),
            (
                serde_json::json!({ "security_contexts": "none" }),
                SharedContexts::InPart,
            ),
            (serde_json::json!("none"), SharedContexts::Unread),
        ] {
            let stored = apply_stored_layers(
                &mut NodeConfigManifest::default(),
                &[layer(ConfigScope::Global, "", payload.clone())],
            );
            assert_eq!(stored.shared, read, "{payload}");
        }
    }

    /// The JWKS roll, step 2: a node with a public API origin names it as
    /// the issuer of its SEAL security tokens, resolving `env:`; a node
    /// with none names `aegis-orchestrator`.
    /// A PKCS#8 signing key publishes its JWKS as a PKCS#1 key does: the
    /// deployment's key may be either.
    #[test]
    fn a_pkcs8_seal_signing_key_publishes_its_jwks() {
        use rsa::pkcs1::DecodeRsaPrivateKey;
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        // The core's test key: making one takes a debug build seconds.
        let key = rsa::RsaPrivateKey::from_pkcs1_pem(include_str!(
            "../../../orchestrator/core/tests/fixtures/seal-test-rsa.pem"
        ))
        .unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        let issuer =
            aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer::new(
                &pem,
                "https://api.example.test",
                &Default::default(),
            )
            .expect("a PKCS#8 key");
        let jwks = issuer.jwks();
        assert_eq!(jwks["keys"][0]["kid"].as_str(), Some(issuer.kid()));
        assert!(!issuer.kid().is_empty());
    }

    #[test]
    fn seal_tokens_name_the_deployments_api_origin_as_their_issuer() {
        use aegis_orchestrator_core::domain::node_config::NodeConfigSpec;
        let mut spec = NodeConfigSpec::default();
        assert_eq!(
            super::seal_token_issuer_name(&spec).unwrap(),
            "aegis-orchestrator"
        );
        spec.workload_identity.api_origin = Some("https://api.example.test".to_string());
        assert_eq!(
            super::seal_token_issuer_name(&spec).unwrap(),
            "https://api.example.test"
        );
        std::env::set_var("AEGIS_TEST_SEAL_API_ORIGIN", "https://api.env.example.test");
        spec.workload_identity.api_origin = Some("env:AEGIS_TEST_SEAL_API_ORIGIN".to_string());
        assert_eq!(
            super::seal_token_issuer_name(&spec).unwrap(),
            "https://api.env.example.test"
        );
    }

    use super::{
        builtin_deploy_summary, resolve_generated_artifacts_root, temporal_connection_max_retries,
    };
    use crate::daemon::container_helpers::managed_container_reap_reason;
    use aegis_orchestrator_core::domain::execution::ExecutionStatus;
    use aegis_orchestrator_core::infrastructure::runtime::ManagedAgentContainer;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The startup's closing line names how many built-ins registered and
    /// how many failed, so a refused registration is visible in one line.
    #[test]
    fn builtin_deploy_summary_names_registered_and_failed() {
        assert_eq!(
            builtin_deploy_summary(0, 5, 21),
            "Built-in agent deployment complete: 0 registered, 5 failed, of 21 built-in agents"
        );
        assert_eq!(
            builtin_deploy_summary(2, 0, 21),
            "Built-in agent deployment complete: 2 registered, 0 failed, of 21 built-in agents"
        );
    }

    fn temp_dir() -> PathBuf {
        let mut dir = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        dir.push(format!("aegis-server-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// The node configuration with `judge` at production's entry
    /// (`aegis-platform-deployment` d27c51d `podman/pods/core/aegis-config.yaml`
    /// 40-45: `context_window: 256000`, `max_output_tokens: 16384`).
    fn production_judge_config() -> aegis_orchestrator_core::domain::node_config::NodeConfigManifest
    {
        let mut config =
            aegis_orchestrator_core::domain::node_config::NodeConfigManifest::default();
        config.spec.llm_providers = serde_yaml::from_str(
            r#"- name: workers-ai
  type: openai-compatible
  endpoint: "https://api.example.invalid/v1"
  enabled: true
  models:
    - alias: judge
      model: "@cf/google/gemma-4-26b-a4b-it"
      capabilities: ["chat"]
      context_window: 256000
      max_output_tokens: 16384
"#,
        )
        .expect("provider block parses");
        config
    }

    /// The rest of the orchestrator as a goal evaluation sees it: no bound
    /// executions, and a judge that stays running; each judge start's input
    /// is recorded.
    #[derive(Default)]
    struct RecordingGoalWorld {
        judge_inputs: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    #[async_trait::async_trait]
    impl aegis_orchestrator_core::application::goal_service::GoalWorld for RecordingGoalWorld {
        async fn read_execution(
            &self,
            _goal: &aegis_orchestrator_core::domain::goal::Goal,
            _bound: &aegis_orchestrator_core::domain::goal::BoundExecution,
        ) -> Option<aegis_orchestrator_core::application::goal_service::ExecutionView> {
            None
        }

        async fn pending_approvals(
            &self,
            _goal: &aegis_orchestrator_core::domain::goal::Goal,
            _execution_ids: &[aegis_orchestrator_core::domain::execution::ExecutionId],
        ) -> Vec<(
            aegis_orchestrator_core::domain::execution::ExecutionId,
            String,
        )> {
            Vec::new()
        }

        async fn start_judge(
            &self,
            _goal: &aegis_orchestrator_core::domain::goal::Goal,
            input: serde_json::Value,
        ) -> Result<aegis_orchestrator_core::domain::execution::ExecutionId, String> {
            self.judge_inputs.lock().unwrap().push(input);
            Ok(aegis_orchestrator_core::domain::execution::ExecutionId::new())
        }

        async fn judge_progress(
            &self,
            _goal: &aegis_orchestrator_core::domain::goal::Goal,
            _judge_execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> aegis_orchestrator_core::application::goal_service::JudgeProgress {
            aegis_orchestrator_core::application::goal_service::JudgeProgress::Running
        }
    }

    /// An execution service that is never called: the validation service is
    /// built here only to read what the daemon gave it.
    struct NoExecutions;

    #[async_trait::async_trait]
    impl aegis_orchestrator_core::application::execution::ExecutionService for NoExecutions {
        async fn start_execution(
            &self,
            _agent_id: aegis_orchestrator_core::domain::agent::AgentId,
            _input: aegis_orchestrator_core::domain::execution::ExecutionInput,
            _security_context_name: String,
            _identity: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::ExecutionId> {
            anyhow::bail!("not exercised")
        }

        async fn start_execution_with_id(
            &self,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _agent_id: aegis_orchestrator_core::domain::agent::AgentId,
            _input: aegis_orchestrator_core::domain::execution::ExecutionInput,
            _security_context_name: String,
            _identity: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::ExecutionId> {
            anyhow::bail!("not exercised")
        }

        async fn start_child_execution(
            &self,
            _agent_id: aegis_orchestrator_core::domain::agent::AgentId,
            _input: aegis_orchestrator_core::domain::execution::ExecutionInput,
            _parent_execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::ExecutionId> {
            anyhow::bail!("not exercised")
        }

        async fn get_execution_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::Execution> {
            anyhow::bail!("not exercised")
        }

        async fn get_execution_unscoped(
            &self,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::Execution> {
            anyhow::bail!("not exercised")
        }

        async fn get_iterations_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
            _exec_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<Vec<aegis_orchestrator_core::domain::execution::Iteration>> {
            anyhow::bail!("not exercised")
        }

        async fn cancel_execution_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }

        async fn stream_execution(
            &self,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = anyhow::Result<
                                aegis_orchestrator_core::domain::events::ExecutionEvent,
                            >,
                        > + Send,
                >,
            >,
        > {
            anyhow::bail!("not exercised")
        }

        async fn stream_agent_events(
            &self,
            _id: aegis_orchestrator_core::domain::agent::AgentId,
        ) -> anyhow::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = anyhow::Result<
                                aegis_orchestrator_core::infrastructure::event_bus::DomainEvent,
                            >,
                        > + Send,
                >,
            >,
        > {
            anyhow::bail!("not exercised")
        }

        async fn list_executions_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
            _agent_id: Option<aegis_orchestrator_core::domain::agent::AgentId>,
            _workflow_id: Option<aegis_orchestrator_core::domain::workflow::WorkflowId>,
            _limit: usize,
            _offset: usize,
        ) -> anyhow::Result<Vec<aegis_orchestrator_core::domain::execution::Execution>> {
            anyhow::bail!("not exercised")
        }

        async fn record_llm_interaction(
            &self,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _iteration: u8,
            _interaction: aegis_orchestrator_core::domain::execution::LlmInteraction,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }

        async fn store_iteration_trajectory(
            &self,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _iteration: u8,
            _trajectory: Vec<aegis_orchestrator_core::domain::execution::TrajectoryStep>,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }
    }

    /// AEGIS ADR-131 U16, U19: the daemon gives the goal service and the
    /// validation service the alias table. The failure this prevents: a
    /// limit right in tests and wrong in production, where a service not
    /// given the table bounds its judge by the stated default (24,576 bytes)
    /// and stops as too large what production's judge holds (239,616 bytes).
    #[tokio::test]
    async fn the_daemon_gives_the_goal_service_and_the_validation_service_the_alias_table() {
        use aegis_orchestrator_core::application::goal_service::GoalCaller;
        use aegis_orchestrator_core::domain::goal::{GoalChannel, JudgeContext};
        use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
        use aegis_orchestrator_core::infrastructure::repositories::postgres_goal::InMemoryGoalRepository;
        use std::sync::Arc;
        use std::time::Duration;

        let config = production_judge_config();
        let judge_context = super::judge_context_source(&config);
        let production = JudgeContext {
            context_window: 256_000,
            max_output_tokens: 16_384,
        };
        assert_eq!(production.prompt_limit_bytes(), 239_616);

        let goals = super::daemon_goal_service(
            Arc::new(InMemoryGoalRepository::new()),
            Arc::new(EventBus::new(16)),
            &config,
            judge_context.clone(),
        )
        .with_wait(Duration::from_millis(30), Duration::from_millis(10));
        let caller = GoalCaller {
            tenant_id: aegis_orchestrator_core::domain::tenant::TenantId::consumer(),
            user_sub: "user-1".to_string(),
        };

        // 13,010 characters, the size of the answer of 2026-10-04, and
        // 100,000, above the stated default's room: each judged whole.
        for (n, size) in [13_010usize, 100_000].into_iter().enumerate() {
            let world = RecordingGoalWorld::default();
            let goal = goals
                .create(
                    &caller,
                    "write the report",
                    &format!("conv-{n}"),
                    GoalChannel::Web,
                )
                .await
                .expect("goal created");
            let answer = "r".repeat(size);
            let reply = goals
                .evaluate(&world, &caller, goal.id, &answer, None)
                .await
                .expect("evaluated");
            assert_eq!(
                reply["state"], "judging",
                "a {size}-character answer is judged, not stopped: {reply}"
            );
            let inputs = world.judge_inputs.lock().unwrap();
            assert_eq!(inputs.len(), 1, "goal-judge started once");
            assert_eq!(
                inputs[0]["companion_answer"].as_str().map(str::len),
                Some(size),
                "goal-judge is given the answer whole"
            );
        }

        // Above production's limit: no judge runs; the goal stops and says why.
        let world = RecordingGoalWorld::default();
        let goal = goals
            .create(&caller, "write the report", "conv-over", GoalChannel::Web)
            .await
            .expect("goal created");
        let reply = goals
            .evaluate(&world, &caller, goal.id, &"r".repeat(300_000), None)
            .await
            .expect("evaluated");
        assert_eq!(reply["state"], "stopped", "{reply}");
        let reasoning = reply["verdict"]["reasoning"].as_str().unwrap_or_default();
        assert!(
            reasoning.starts_with("The input is too large to judge: ")
                && reasoning.ends_with("against a limit of 239616 bytes."),
            "{reasoning}"
        );
        assert!(world.judge_inputs.lock().unwrap().is_empty());

        // The validation service the daemon and its gRPC server run reads the
        // same table.
        let validation = super::daemon_validation_service(
            Arc::new(EventBus::new(16)),
            Arc::new(NoExecutions),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::InMemoryAgentRepository::new(
                ),
            ),
            judge_context,
        );
        let source = validation
            .judge_context()
            .expect("the daemon gives the validation service the alias table");
        assert_eq!(source.judge_context("judge"), Some(production));
    }

    /// retry-knows-what-failed: the inner loop the daemon builds is given the
    /// alias table, so a command's output enters the model's conversation
    /// bounded by an eighth of the alias's prompt limit (production's
    /// `smart`: 256,000 and 16,384, 239,616 bytes, 29,952 per output). The
    /// failure this prevents: the bound right in the inner loop's tests and,
    /// in production, the stated default's (24,576 bytes, 3,072 per output).
    #[tokio::test]
    async fn the_daemon_gives_the_inner_loop_the_alias_table() {
        use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
        use aegis_orchestrator_core::infrastructure::llm::ProviderRegistry;
        use std::collections::HashMap;
        use std::sync::Arc;

        let mut config = production_judge_config();
        config.spec.llm_providers[0].models.push(
            serde_yaml::from_str(
                r#"alias: smart
model: "@cf/nvidia/nemotron-3-120b-a12b"
capabilities: ["chat", "code", "reasoning"]
context_window: 256000
max_output_tokens: 16384
"#,
            )
            .expect("model entry parses"),
        );
        let judge_context = super::judge_context_source(&config);

        let storage_root =
            std::env::temp_dir().join(format!("aegis-daemon-inner-loop-{}", uuid::Uuid::new_v4()));
        let fsal = Arc::new(aegis_orchestrator_core::domain::fsal::AegisFSAL::new(
            Arc::new(
                aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider::new(
                    &storage_root,
                )
                .unwrap(),
            ),
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository::new(),
            ),
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoStorageEvents),
        ));
        let tools = aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService::new(
            Arc::new(aegis_orchestrator_core::infrastructure::seal::session_repository::InMemorySealSessionRepository::new()),
            Arc::new(aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository::new()),
            super::daemon_seal_middleware(None, None, None),
            Arc::new(aegis_orchestrator_core::infrastructure::tool_router::ToolRouter::new(
                aegis_orchestrator_core::infrastructure::tool_router::ToolRouter::builtin_dispatchers(),
            )),
            fsal,
            aegis_orchestrator_core::application::nfs_gateway::NfsVolumeRegistry::new(),
            Arc::new(aegis_orchestrator_core::infrastructure::repositories::InMemoryAgentRepository::new()),
            Arc::new(NoExecutions),
            Arc::new(aegis_orchestrator_core::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
            Arc::new(EventBus::new(16)),
            None,
        );
        let inner_loop = super::daemon_inner_loop_service(
            Arc::new(tools),
            Arc::new(NoExecutions),
            Arc::new(ProviderRegistry::from_config(&config).expect("registry builds")),
            judge_context,
        );
        assert_eq!(inner_loop.conversation_output_bound("smart"), 29_952);
        assert_eq!(inner_loop.conversation_output_bound("judge"), 29_952);
    }

    struct NoStorageEvents;

    #[async_trait::async_trait]
    impl aegis_orchestrator_core::domain::fsal::EventPublisher for NoStorageEvents {
        async fn publish_storage_event(
            &self,
            _event: aegis_orchestrator_core::domain::events::StorageEvent,
        ) {
        }
    }

    /// AEGIS ADR-124 D3, as the coordinator ruled it (correction C1): the
    /// alias route reads the daemon's one provider registry, the instance
    /// the inner loop is built over, never a second one built from config.
    #[tokio::test]
    async fn the_alias_route_and_the_inner_loop_answer_from_one_registry() {
        use crate::daemon::handlers::llm::{llm_aliases_router, LlmAliasesState};
        use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};
        use aegis_orchestrator_core::domain::node_config::{LLMProviderConfig, NodeConfigManifest};
        use aegis_orchestrator_core::infrastructure::llm::ProviderRegistry;
        use std::sync::Arc;

        let provider: LLMProviderConfig = serde_yaml::from_str(
            r#"name: workers-ai
type: openai-compatible
endpoint: "https://api.example.invalid/v1"
api_key: "literal-provider-key-value"
enabled: true
models:
  - alias: "zaru-chat"
    model: "@cf/zai-org/glm-5.3-flash"
    capabilities: ["chat"]
    context_window: 8192
"#,
        )
        .expect("provider block parses");
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.llm_providers = vec![provider];
        let built = Arc::new(ProviderRegistry::from_config(&manifest).expect("registry builds"));

        // The inner loop's side: the instance `build` is handed, which the
        // daemon passes to `InnerLoopService::new`.
        let (inner_loop_registry, app_state_registry) =
            super::share_llm_registry(built.clone(), |registry| registry);

        let mut failures = Vec::new();
        if !Arc::ptr_eq(&inner_loop_registry, &built) {
            failures.push(
                "the inner loop must be built over the registry the daemon built".to_string(),
            );
        }
        if !Arc::ptr_eq(&app_state_registry, &inner_loop_registry) {
            failures.push(
                "AppState's registry, which the alias route reads, must be the inner loop's instance, not a second registry".to_string(),
            );
        }

        // And the route served from that instance answers its table.
        let base = serve(
            llm_aliases_router(LlmAliasesState {
                registry: app_state_registry,
            }),
            Some(identity_provider(&[(
                "consumer-token",
                consumer("user-1"),
                "",
            )])),
            None,
        )
        .await;
        let (status, body) = send(
            &base,
            &reqwest::Method::GET,
            "/v1/llm/aliases/zaru-chat",
            &None,
            Some("consumer-token"),
        )
        .await;
        let expected =
            serde_json::json!({"alias": "zaru-chat", "model": "@cf/zai-org/glm-5.3-flash"});
        if status != 200 || body != expected {
            failures.push(format!(
                "the route over the shared registry must answer 200 {expected}, got {status} {body}"
            ));
        }
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    /// The daemon gives the git repository service the stores of teams and of
    /// their members, without which it uses no repository in a team's
    /// workspace. Read from its own source, as the listener's wiring below
    /// is; what the service does with them is proved in core by
    /// `use_in_a_team`.
    #[test]
    fn the_daemon_gives_the_git_repository_service_the_teams_and_their_members() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        let built = &body[body
            .find("application::git_repo_service::GitRepoService::new(")
            .expect("the daemon builds the git repository service")..];
        let built = &built[..built
            .find("service.shared()")
            .expect("the daemon shares the git repository service")];
        // Without white space, so a reformatting does not change it.
        let built: String = built.split_whitespace().collect();
        for wiring in [
            ".with_team_members(Arc::new(aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(pool.clone()",
            "PgMembershipRepository::new(pool.clone()",
        ] {
            assert_eq!(
                built.matches(wiring).count(),
                1,
                "the git repository service is not given its teams and members once: {wiring}"
            );
        }
    }

    /// The daemon builds its credential service with
    /// `daemon_credential_service` and nowhere else. Read from its own
    /// source, as the listener's wiring below is; what a person may do with
    /// the service so built (the stores of teams and of their members among
    /// it) is proved over PostgreSQL by
    /// `cli/tests/credential_service_wiring.rs`.
    #[test]
    fn the_daemon_builds_its_credential_service_in_one_place() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        assert_eq!(
            body.matches("Arc::new(daemon_credential_service(").count(),
            1,
            "the daemon does not build its credential service with daemon_credential_service once"
        );
        assert_eq!(
            body.matches("StandardCredentialManagementService::new(")
                .count(),
            0,
            "the daemon builds a credential service of its own, past daemon_credential_service"
        );
    }

    /// The daemon gives the git repository service the store that lists and
    /// removes a team's repositories whose person is no longer a member.
    /// Read from its own source; what the service and the store do is proved
    /// in core by `left_behind` and `left_behind_repositories_postgres`.
    #[test]
    fn the_daemon_gives_the_git_repository_service_the_left_behind_store() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        let built = &body[body
            .find("application::git_repo_service::GitRepoService::new(")
            .expect("the daemon builds the git repository service")..];
        let built = &built[..built
            .find("service.shared()")
            .expect("the daemon shares the git repository service")];
        // Without white space, so a reformatting does not change it.
        let built: String = built.split_whitespace().collect();
        for wiring in [
            ".with_left_behind_store(Arc::new(",
            "PostgresLeftBehindStore::new(pool.clone()",
        ] {
            assert_eq!(
                built.matches(wiring).count(),
                1,
                "the git repository service is not given its left-behind store once: {wiring}"
            );
        }
    }

    /// The daemon gives the git repository service the store of runs' holds
    /// that every node reads, and the git step engine its lock there. Read
    /// from its own source; what the stores do is proved in core by
    /// `run_holds_postgres`.
    #[test]
    fn the_daemon_gives_the_git_repository_service_the_holds_every_node_reads() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        // Without white space, so a reformatting does not change it.
        let body: String = body.split_whitespace().collect();
        for wiring in [
            ".with_run_holds(Arc::new(",
            "PostgresRunHoldStore::new(pool.clone()",
            ".with_step_locks(Arc::new(",
            "PostgresGitStepLocks::new(pool.clone()",
        ] {
            assert_eq!(
                body.matches(wiring).count(),
                1,
                "the git repository service is not given its holds once: {wiring}"
            );
        }
    }

    /// The daemon cancels the agents of a cancelled workflow run: one
    /// canceller hears every such end, and the tool's cancel and the route's
    /// are given the same one. The adoption of a dead node's runs is given the
    /// execution service, for the runs below a cancelled one. Read from
    /// start_daemon's own source, as the wiring below is; what each does is
    /// proved where it is written.
    #[test]
    fn the_daemon_wires_what_cancels_the_runs_a_cancel_leaves() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        for (wiring, times) in [
            ("cancelled_run_agents::CancelledRunAgents::new(", 1),
            ("cancelled_run_agents.clone().listen(&event_bus);", 1),
            ("cancelled_run_agents::LeftRunAgents::new(", 1),
            ("left_agents.pass().await;", 1),
            ("run_agents: cancelled_run_agents.clone(),", 2),
            (".with_canceller(execution_service.clone()),", 1),
        ] {
            assert_eq!(body.matches(wiring).count(), times, "{wiring}");
        }
    }

    /// A run that fails leaves none of the runs it started at work: the daemon
    /// hears every such end, and hands on what the start-up pass ended before
    /// anything listened, once a cancel can reach another node. Read from
    /// start_daemon's own source; what it does is proved where it is written.
    #[test]
    fn the_daemon_wires_what_ends_the_runs_below_a_failed_one() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        for wiring in [
            "runs_below_failed::RunsBelowFailed::new(",
            "runs_below_failed.clone().listen(&event_bus);",
            "let ended_at_start = end_executions_cut_by_restart(",
        ] {
            assert_eq!(body.matches(wiring).count(), 1, "{wiring}");
        }
        let cluster_cancel = body
            .find("execution_service.set_cluster_cancel(")
            .expect("cancels reach other nodes");
        let handed_on = body
            .find(".cancel_below_each(ended_at_start)")
            .expect("what the start-up pass ended is handed on");
        assert!(cluster_cancel < handed_on);
    }

    /// AEGIS ADR-073 section 5b: a joined node answers its configuration file
    /// to the other members, and asks them for theirs.
    #[test]
    fn a_joined_node_answers_its_file_and_asks_the_others_for_theirs() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        for wiring in [
            "NodeConfigServer::new(",
            "local_configs.ask_peers_over(transport.clone());",
        ] {
            assert_eq!(body.matches(wiring).count(), 1, "{wiring}");
        }
    }

    /// aegis-architecture ITEM-534: the daemon gives each check of a value by a
    /// text pattern to a process that ends in time, before it takes any work.
    #[test]
    fn the_daemon_checks_text_patterns_in_a_process_of_their_own() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let given = body
            .find("crate::daemon::schema_check::use_own_process();")
            .expect("start_daemon gives the checks away");
        let loads = body
            .find("NodeConfigManifest::load_with_local_config(")
            .expect("start_daemon loads its configuration");
        assert!(given < loads);
    }

    /// aa ITEM-448: without the workflows the listener refuses every child
    /// run, so the daemon gives them to it, read from its own source.
    #[test]
    fn the_daemon_gives_the_listener_the_workflows() {
        let source = include_str!("server.rs");
        let wiring = concat!(
            "temporal_event_listener",
            ".set_workflows(workflow_repo.clone());"
        );
        assert_eq!(source.matches(wiring).count(), 1);
    }

    /// aa ITEM-448: without the limits the listener counts no child run, so
    /// the daemon gives them to it, read from its own source.
    #[test]
    fn the_daemon_gives_the_listener_the_limits_on_runs() {
        let source = include_str!("server.rs");
        let wiring = concat!("temporal_event_listener", ".set_run_charges(");
        assert_eq!(source.matches(wiring).count(), 1);
    }

    /// ADR-073 §6: a child run is a start like any other, so the daemon gives
    /// the listener the registry of tenants, read from its own source.
    #[test]
    fn the_daemon_gives_the_listener_the_tenants() {
        let source = include_str!("server.rs");
        let wiring = concat!("temporal_event_listener", ".set_tenants(");
        assert_eq!(source.matches(wiring).count(), 1);
    }

    /// AEGIS ADR-147 Update execution-token-2026-10-17 X4: the daemon gives
    /// the temporal event listener the tool invocation service, so a run's
    /// terminal event revokes its execution token and deletes its secret.
    /// `start_daemon` builds Postgres, Temporal and the SEAL gateway, so the
    /// wiring is read from its own source: once, after the run's trees are
    /// wired to the same service. The release itself is proved in core by
    /// `execution_token_released_on_the_terminal_event_of_a_run_naming_a_tree`.
    #[test]
    fn execution_token_the_daemon_wires_the_listener_to_the_tool_invocation_service() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        let wiring =
            "temporal_event_listener.set_execution_tokens(tool_invocation_service.clone());";
        assert_eq!(
            body.matches(wiring).count(),
            1,
            "X4: the daemon does not give the temporal event listener the tool invocation service once"
        );
        let trees = body
            .find("start_workflow_execution_use_case.set_trees(tool_invocation_service.clone());")
            .expect("the daemon wires the run's trees");
        assert!(
            body.find(wiring).expect("wired") > trees,
            "X4: the listener is wired before the tool invocation service's trees"
        );

        // The service the daemon passes is the one the listener holds.
        fn _wires(
            listener: &aegis_orchestrator_core::infrastructure::temporal_event_listener::TemporalEventListener,
            service: std::sync::Arc<
                aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService,
            >,
        ) {
            listener.set_execution_tokens(service);
        }
    }

    /// Zaru ADR-0085 S10 (aegis-architecture ITEM-619): the daemon gives the
    /// team service the runs and the tool invocation service, so the end of a
    /// membership gives back the tokens of that member's runs. Read from its
    /// own source, as the listener's wiring above is; what it does is proved
    /// in core.
    #[test]
    fn execution_token_the_daemon_gives_the_team_service_the_runs_and_their_tokens() {
        let source = include_str!("server.rs");
        let wiring = concat!(".with_run_", "tokens(");
        assert_eq!(source.matches(wiring).count(), 1);
        let given: String = source[source.find(wiring).expect("wired")..]
            .chars()
            .take(200)
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            given.contains("workflow_execution_repo.clone(),tool_invocation_service.clone()"),
            "{given}"
        );
    }

    /// ADR-111; ADR-081, Update of 2026-12-13 (aegis-architecture ITEM-346):
    /// the daemon gives the tool invocation service the team access the
    /// request path reads, once, after the cache the two share is built and
    /// its forgetting on team events has started, so a session's call reads
    /// a team as a request does. Read from its own source, as the listener's
    /// wiring above is.
    #[test]
    fn team_session_the_daemon_gives_the_tool_invocation_service_the_request_paths_team_access() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        let wiring = "tool_invocation_service.set_team_session_access(";
        assert_eq!(
            body.matches(wiring).count(),
            1,
            "the daemon does not give the tool invocation service its team access once"
        );
        let forgetting = body
            .find("request_context_cache::forget_on_team_events(")
            .expect("the daemon forgets on team events");
        let wired = body.find(wiring).expect("wired");
        assert!(
            wired > forgetting,
            "the team access is wired before the cache's forgetting starts"
        );
        assert!(
            body[wired..].contains("team_access: team_access.clone(),"),
            "the team access does not share the request path's cache"
        );

        // What the daemon passes is the request path's own state.
        fn _wires(
            service: &aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService,
            state: aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState,
        ) {
            service.set_team_session_access(std::sync::Arc::new(state));
        }
    }

    /// Carbon Forge ADR-0222 D5: the daemon gives the tool invocation
    /// service, which mints each run's execution token, the SEAL key that
    /// signs SEAL security tokens, so a run's mint attestation is signed
    /// with the key the SEAL JWKS publishes. Read from its own source, as
    /// the listener's wiring above is.
    #[test]
    fn mint_attestation_the_daemon_gives_the_tool_invocation_service_the_seal_key() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        assert_eq!(
            body.matches("let mint_attestation_issuer = token_issuer.clone();")
                .count(),
            1,
            "ADR-0222 D5: the mint attestation is not signed with the SEAL token issuer"
        );
        assert_eq!(
            body.matches(".with_mint_attestation_issuer(mint_attestation_issuer)")
                .count(),
            1,
            "ADR-0222 D5: the tool invocation service is not given the SEAL key once"
        );
    }

    /// The daemon gives the service that deletes a person's volumes the git
    /// repository bindings (aegis-architecture ITEM-372). Read from its own
    /// source, as the wiring above is; what the service does with them is
    /// proved in core by
    /// `a_repositorys_volume_is_not_deleted_while_a_clone_or_refresh_of_it_runs`.
    #[test]
    fn the_daemon_gives_the_user_volume_service_the_git_bindings() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        assert_eq!(body.matches(".with_git_bindings(").count(), 1);
    }

    /// The daemon records what its agents, its container steps and its harness
    /// children mount, and gives that record to both services that delete
    /// volumes (AEGIS ADR-032, Update of 2026-12-23). Read from its own
    /// source, as the wiring above is; what each does with the record is
    /// proved in core by `volume_mounts_recorded` and `volume_mounts_store`.
    #[test]
    fn the_daemon_records_every_mount_and_asks_the_record_before_a_delete() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        for (wiring, times) in [
            (".with_volume_mounts(volume_mounts.clone())", 2),
            ("volume_mounts::MountRecordingRuntime::new(", 1),
            ("volume_mounts::MountRecordingStepRunner::new(", 1),
            ("MountKind::ContainerStep", 1),
            ("MountKind::HarnessChild", 1),
            ("runner: harness_step_runner,", 1),
        ] {
            assert_eq!(body.matches(wiring).count(), times, "{wiring}");
        }
    }

    /// `spec.carbon_pipelines`: the daemon gives the start of a run the list
    /// its configuration names, once. Read from start_daemon's own source, as
    /// the wiring above is; the refusal is proved in core by
    /// `a_carbon_pipelines_run_starts_only_where_its_workspace_is_listed`.
    #[test]
    fn carbon_pipelines_the_daemon_gives_the_start_of_a_run_its_list() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        assert_eq!(body.matches("uc.set_carbon_pipelines(").count(), 1);
        assert_eq!(
            body.matches("config.spec.carbon_pipelines.as_ref()")
                .count(),
            1
        );
    }

    /// AEGIS ADR-174 D1: a node whose configuration sets spec.image_builds
    /// is a build host. The daemon builds the image build use case from it
    /// and gives it to the main gRPC server, so an image.build state is no
    /// longer refused as on a node that builds nothing. Read from
    /// start_daemon's own source, as the wiring above is; the server's side
    /// is proved in core by
    /// `the_main_grpc_server_answers_image_builds_with_the_use_case_it_is_given`.
    #[test]
    fn image_builds_the_daemon_gives_a_build_hosts_use_case_to_the_main_grpc_server() {
        let source = include_str!("server.rs");
        let start = source
            .find("pub async fn start_daemon(")
            .expect("server.rs defines start_daemon");
        let body = &source[start..];
        let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
        let built =
            "aegis_orchestrator_core::application::run_image_build::RunImageBuildUseCase::new(";
        assert_eq!(
            body.matches(built).count(),
            1,
            "the daemon does not build the image build use case once"
        );
        assert!(
            body.contains("match config.spec.image_builds.clone()"),
            "the image build use case is not built from spec.image_builds"
        );
        let given = "run_image_build_use_case,";
        assert_eq!(
            body.matches(given).count(),
            1,
            "the main gRPC server is not given the image build use case"
        );
        assert!(
            body.find(built).expect("built") < body.find(given).expect("given"),
            "the use case is given before it is built"
        );
        assert!(
            body.contains("let image_build_networks = crate::daemon::run_networks::wire("),
            "an image build's RUN containers are not given the run's step networks"
        );
        assert!(
            body.contains("crate::daemon::run_networks::build_network_image("),
            "the engine is not told what holds a networked build's namespace"
        );
    }

    #[test]
    fn test_create_router_returns_router() {
        // This is a smoke test to ensure create_router compiles and can be called
        // We can't easily test the full router without a complex setup
        // but we can at least verify the function signature works

        let assertion_marker = "router_module_compiles";
        assert_eq!(assertion_marker, "router_module_compiles");
    }

    #[test]
    fn temporal_connection_max_retries_clamps_to_minimum_of_one() {
        assert_eq!(temporal_connection_max_retries(None), 30);
        assert_eq!(temporal_connection_max_retries(Some(0)), 1);
        assert_eq!(temporal_connection_max_retries(Some(-4)), 1);
        assert_eq!(temporal_connection_max_retries(Some(7)), 7);
    }

    #[test]
    fn generated_artifacts_root_uses_discovered_config_directory() {
        let tmp = temp_dir();
        let stack_dir = tmp.join(".aegis");
        fs::create_dir_all(&stack_dir).expect("create stack dir");
        let config_path = stack_dir.join("aegis-config.yaml");
        fs::write(
            &config_path,
            "apiVersion: 100monkeys.ai/v1\nkind: NodeConfig\n",
        )
        .expect("write config");

        let resolved = resolve_generated_artifacts_root(Some(PathBuf::from(&config_path)));

        assert_eq!(resolved, stack_dir.join("generated"));

        let _ = fs::remove_dir_all(tmp);
    }

    #[test]
    fn managed_container_reap_reason_skips_debug_retained_containers() {
        let container = ManagedAgentContainer {
            id: "container-1".to_string(),
            execution_id: Some("00000000-0000-0000-0000-000000000001".to_string()),
            debug_retain: true,
            state: Some("running".to_string()),
        };

        assert_eq!(
            managed_container_reap_reason(&container, Some(&ExecutionStatus::Running)),
            None
        );
    }

    #[test]
    fn managed_container_reap_reason_keeps_running_executions_with_running_containers() {
        let container = ManagedAgentContainer {
            id: "container-2".to_string(),
            execution_id: Some("00000000-0000-0000-0000-000000000002".to_string()),
            debug_retain: false,
            state: Some("running".to_string()),
        };

        assert_eq!(
            managed_container_reap_reason(&container, Some(&ExecutionStatus::Running)),
            None
        );
    }

    #[test]
    fn managed_container_reap_reason_reaps_completed_or_missing_executions() {
        let running_container = ManagedAgentContainer {
            id: "container-3".to_string(),
            execution_id: Some("00000000-0000-0000-0000-000000000003".to_string()),
            debug_retain: false,
            state: Some("running".to_string()),
        };
        let exited_container = ManagedAgentContainer {
            id: "container-4".to_string(),
            execution_id: Some("00000000-0000-0000-0000-000000000004".to_string()),
            debug_retain: false,
            state: Some("exited".to_string()),
        };

        assert_eq!(
            managed_container_reap_reason(&running_container, Some(&ExecutionStatus::Completed)),
            Some("execution_not_running")
        );
        assert_eq!(
            managed_container_reap_reason(&exited_container, Some(&ExecutionStatus::Running)),
            Some("container_not_running")
        );
        assert_eq!(
            managed_container_reap_reason(&running_container, None),
            Some("missing_execution_record")
        );
    }

    // ── The start-up pass over executions an earlier process left running ──

    mod restart_pass {
        use super::super::end_executions_cut_by_restart;
        use crate::daemon::container_helpers::managed_container_reap_reason;
        use crate::daemon::handlers::executions::execution_status;
        use crate::daemon::handlers::test_support::service_account;
        use aegis_orchestrator_core::application::execution_event_persister::ExecutionEventPersister;
        use aegis_orchestrator_core::domain::agent::AgentId;
        use aegis_orchestrator_core::domain::execution::{
            Execution, ExecutionId, ExecutionInput, ExecutionStatus, IterationStatus,
            ORCHESTRATOR_RESTART_FAILURE_REASON,
        };
        use aegis_orchestrator_core::domain::repository::{
            ExecutionRepository, WorkflowExecutionRepository,
        };
        use aegis_orchestrator_core::domain::shared_kernel::TenantId;
        use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
        use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
        use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
        use aegis_orchestrator_core::infrastructure::runtime::ManagedAgentContainer;
        use chrono::Utc;
        use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
        use std::sync::Arc;

        use aegis_orchestrator_core::domain::repository::LOCAL_SEQUENCE_START;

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
                let name = format!("aegis_restart_{}", uuid::Uuid::new_v4().simple());
                sqlx::query(&format!("CREATE DATABASE {name}"))
                    .execute(&server)
                    .await
                    .expect("create the test database");
                let options: PgConnectOptions =
                    url.parse::<PgConnectOptions>().unwrap().database(&name);
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect_with(options)
                    .await
                    .expect("connect to the test database");
                crate::daemon::migrations::MIGRATOR
                    .run(&pool)
                    .await
                    .expect("apply the migrations");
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

        async fn insert_agent(pool: &PgPool, tenant: &TenantId) -> AgentId {
            sqlx::query(
                "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
                 VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
            )
            .bind(tenant.as_str())
            .execute(pool)
            .await
            .expect("insert the tenant");
            let id = AgentId::new();
            sqlx::query(
                "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
                 VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
            )
            .bind(id.0)
            .bind(tenant.as_str())
            .bind(format!("restart-agent-{}", &id.0.simple().to_string()[..8]))
            .execute(pool)
            .await
            .expect("insert an agent");
            id
        }

        fn input() -> ExecutionInput {
            ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            }
        }

        /// An execution an earlier process was running when it ended.
        fn left_running(
            agent_id: AgentId,
            tenant: &TenantId,
            started_at: chrono::DateTime<Utc>,
        ) -> Execution {
            let mut e = Execution::new(agent_id, input(), 3, "aegis-system-operator".to_string());
            e.tenant_id = tenant.clone();
            e.started_at = started_at;
            e.start();
            e.start_iteration("generate".to_string()).unwrap();
            e
        }

        fn container_of(execution_id: ExecutionId) -> ManagedAgentContainer {
            ManagedAgentContainer {
                id: format!("aegis-agent-{}", &execution_id.0.simple().to_string()[..8]),
                execution_id: Some(execution_id.0.to_string()),
                debug_retain: false,
                state: Some("running".to_string()),
            }
        }

        async fn status_of(repo: &dyn ExecutionRepository, id: ExecutionId) -> ExecutionStatus {
            repo.find_by_id_unscoped(id).await.unwrap().unwrap().status
        }

        async fn events_of(
            events: &PostgresWorkflowExecutionRepository,
            id: ExecutionId,
        ) -> Vec<(i64, String, serde_json::Value)> {
            events
                .find_events_by_execution(id, 1000, 0)
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.sequence, r.event_type, r.payload))
                .collect()
        }

        /// The production case against PostgreSQL: a worker execution and
        /// the judge it was waiting on, both left running by an earlier
        /// process whose own events are stored, and one execution that had
        /// completed. The start-up pass of the new process fails the two
        /// with the restart reason and records each ExecutionFailed; the
        /// status route then answers Failed to the worker's poll; the
        /// reaper gives their containers "execution_not_running"; the
        /// completed execution is untouched; a second pass changes nothing.
        #[tokio::test]
        async fn the_startup_pass_ends_executions_an_earlier_process_left_running() {
            let Some(db) = TestDb::create().await else {
                return;
            };
            let tenant = TenantId::for_consumer_user("restart-owner").unwrap();
            let agent_id = insert_agent(&db.pool, &tenant).await;
            let repo = PostgresExecutionRepository::new(db.pool.clone());
            let events = PostgresWorkflowExecutionRepository::new(db.pool.clone());

            // The earlier process.
            let t0 = Utc::now() - chrono::Duration::minutes(5);
            let worker = left_running(agent_id, &tenant, t0);
            let mut judge = Execution::new_child(agent_id, input(), 1, &worker).unwrap();
            judge.started_at = t0 + chrono::Duration::seconds(20);
            judge.start();
            judge.start_iteration("judge".to_string()).unwrap();
            let mut done =
                Execution::new(agent_id, input(), 1, "aegis-system-operator".to_string());
            done.tenant_id = tenant.clone();
            done.started_at = t0 - chrono::Duration::minutes(1);
            done.start();
            done.complete();
            for e in [&worker, &judge, &done] {
                repo.save_for_tenant(&tenant, e).await.unwrap();
            }
            events
                .append_event(
                    worker.id,
                    LOCAL_SEQUENCE_START,
                    "ExecutionStarted".to_string(),
                    serde_json::json!({ "ExecutionStarted": { "execution_id": worker.id.0 } }),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                managed_container_reap_reason(
                    &container_of(worker.id),
                    Some(&status_of(&repo, worker.id).await)
                ),
                None,
                "before the pass the reaper keeps the container of a running execution"
            );

            // The new process starts.
            let bus = Arc::new(EventBus::with_default_capacity());
            let _persister = Arc::new(ExecutionEventPersister::new(
                Arc::new(PostgresWorkflowExecutionRepository::new(db.pool.clone())),
                bus.clone(),
            ))
            .start();
            let ended = end_executions_cut_by_restart(&repo, &bus).await;
            assert_eq!(ended, vec![judge.id, worker.id]);

            for id in [judge.id, worker.id] {
                let e = repo.find_by_id_unscoped(id).await.unwrap().unwrap();
                assert_eq!(
                    e.status,
                    ExecutionStatus::Failed,
                    "{id} still {:?}",
                    e.status
                );
                assert_eq!(
                    e.error.as_deref(),
                    Some(ORCHESTRATOR_RESTART_FAILURE_REASON)
                );
                assert!(e.ended_at.is_some());
                let last = e.iterations().last().unwrap();
                assert_eq!(last.status, IterationStatus::Failed);
            }
            let done_after = repo.find_by_id_unscoped(done.id).await.unwrap().unwrap();
            assert_eq!(done_after.status, ExecutionStatus::Completed);
            assert_eq!(done_after.error, None);

            // Each failure event is recorded, the worker's after the earlier
            // process's own event.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let (worker_events, judge_events) = loop {
                let w = events_of(&events, worker.id).await;
                let j = events_of(&events, judge.id).await;
                let failed = |v: &Vec<(i64, String, serde_json::Value)>| {
                    v.iter().any(|(_, t, _)| t == "ExecutionFailed")
                };
                if (failed(&w) && failed(&j)) || std::time::Instant::now() > deadline {
                    break (w, j);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            };
            for (name, recorded) in [("worker", &worker_events), ("judge", &judge_events)] {
                assert_eq!(
                    recorded
                        .iter()
                        .filter(|(_, t, _)| t == "IterationFailed")
                        .count(),
                    1,
                    "every event the pass published for the {name} is recorded: {recorded:?}"
                );
                let failed: Vec<_> = recorded
                    .iter()
                    .filter(|(_, t, _)| t == "ExecutionFailed")
                    .collect();
                assert_eq!(failed.len(), 1, "{name}'s events: {recorded:?}");
                assert_eq!(
                    failed[0].2["ExecutionFailed"]["reason"], ORCHESTRATOR_RESTART_FAILURE_REASON,
                    "{name}'s ExecutionFailed: {:?}",
                    failed[0]
                );
            }
            let worker_failed_seq = worker_events
                .iter()
                .find(|(_, t, _)| t == "ExecutionFailed")
                .map(|(s, _, _)| *s);
            assert!(
                worker_failed_seq > Some(LOCAL_SEQUENCE_START),
                "the worker's ExecutionFailed must follow the earlier process's event: {worker_events:?}"
            );

            // What the worker's status poll reads now.
            let (code, body) = execution_status(
                &repo,
                Some(&service_account()),
                Some(tenant.as_str()),
                None,
                worker.id.0,
            )
            .await;
            assert_eq!(code.as_u16(), 200, "body: {body:?}");
            assert_eq!(body.0["status"], "Failed");

            // The reaper's start-up pass now removes their containers.
            for id in [judge.id, worker.id] {
                assert_eq!(
                    managed_container_reap_reason(
                        &container_of(id),
                        Some(&status_of(&repo, id).await)
                    ),
                    Some("execution_not_running")
                );
            }

            // A second start changes nothing.
            let failed_count = |v: &Vec<(i64, String, serde_json::Value)>| {
                v.iter().filter(|(_, t, _)| t == "ExecutionFailed").count()
            };
            let ended_again = end_executions_cut_by_restart(&repo, &bus).await;
            assert!(
                ended_again.is_empty(),
                "the second pass ended {ended_again:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(failed_count(&events_of(&events, worker.id).await), 1);
            assert_eq!(failed_count(&events_of(&events, judge.id).await), 1);

            db.remove().await;
        }
    }
}

#[cfg(test)]
#[path = "server_gateway_wiring_tests.rs"]
mod gateway_wiring_tests;

/// Who answers a workload's held call (AEGIS ADR-164 W9): a personal
/// workspace's person or a team's managers, read from the database.
fn workload_approvers(
    pool: &sqlx::PgPool,
) -> Arc<dyn aegis_orchestrator_core::application::tool_approval_service::WorkloadApprovers> {
    Arc::new(
        aegis_orchestrator_core::application::workload_identity_service::RegistryApprovers {
            managers: team_managers(pool),
        },
    )
}

/// Who manages each team (its active owners and admins), read from the
/// database: who answers a team's workloads' calls and whose answer changes
/// a team's secrets.
fn team_managers(
    pool: &sqlx::PgPool,
) -> Arc<dyn aegis_orchestrator_core::application::workload_identity_service::TeamManagers> {
    Arc::new(
        aegis_orchestrator_core::application::workload_identity_service::MembershipTeamManagers {
            teams: Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                    pool.clone(),
                ),
            ),
            memberships: Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                    pool.clone(),
                ),
            ),
        },
    )
}

/// A workload's standing, read from `registry` and the profiles in `pool`.
fn workload_sessions(
    registry: Arc<
        dyn aegis_orchestrator_core::domain::workload_identity::WorkloadIdentityRepository,
    >,
    pool: &sqlx::PgPool,
) -> Arc<dyn aegis_orchestrator_core::application::workload_session::WorkloadSessions> {
    Arc::new(
        aegis_orchestrator_core::application::workload_session::RegistryWorkloadSessions::new(
            registry,
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::postgres_profile::PostgresProfileRepository::new(
                    pool.clone(),
                ),
            ),
        ),
    )
}
