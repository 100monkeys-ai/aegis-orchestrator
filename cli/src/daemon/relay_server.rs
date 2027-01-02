// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Relay-coordinator boot path (ADR-117).
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Self-contained boot path for `cluster.role = relay-coordinator`.
//!
//! The Relay Coordinator is a specialized deployment of the orchestrator
//! binary (e.g. `relay.myzaru.com`) that brokers gRPC streams between
//! Zaru / orchestrator-core and user-installed Edge Daemons. It hosts no
//! agent execution, no FSAL/NFS/FUSE volume infrastructure, and no
//! workflow engine — it serves only `NodeClusterService` over the cluster
//! gRPC port.
//!
//! Initializing the full daemon stack on a relay is incorrect (and
//! historically panicked at storage init because `spec.storage` is absent
//! from a relay's config). This module replaces the entire post-IAM
//! boot sequence with a relay-only subset.

use anyhow::{Context, Result};
use sqlx::postgres::PgPool;
use std::sync::Arc;
use tracing::{debug, info};

use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::iam::IdentityProvider;
use aegis_orchestrator_core::domain::node_config::{resolve_env_value, NodeConfigManifest};
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::node_cluster_service_server::NodeClusterServiceServer;
use aegis_orchestrator_core::infrastructure::aegis_edge_run_proto::edge_run_network_server::EdgeRunNetworkServer;
use aegis_orchestrator_core::infrastructure::cluster::NodeClusterServiceHandler;
use aegis_orchestrator_core::infrastructure::edge::service_transit::EdgeRunRelay;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager;
use aegis_orchestrator_core::presentation::grpc::health::{
    postgres_readiness, service_name, GrpcHealth, ReadinessCheck,
};
use std::future::Future;
use std::time::Duration;
use tokio::net::TcpListener;
use tonic::transport::server::TcpIncoming;
use tonic::transport::ServerTlsConfig;

use aegis_orchestrator_core::infrastructure::cluster::cluster_tls::network_server_tls;

#[cfg(test)]
#[path = "relay_stream_records_tests.rs"]
mod stream_records_tests;

/// Run the relay-coordinator boot path: initialize the cluster gRPC server
/// (NodeClusterService with edge + IssueEnrollmentToken capabilities) and
/// idle on the spawned task. Returns when SIGTERM is observed by the
/// process supervisor.
///
/// This function deliberately reuses the early-init bits already built by
/// `start_daemon` (config, db_pool, event_bus, iam_service) so that role
/// dispatch happens at exactly one branch point in the daemon entrypoint.
pub async fn run_relay_coordinator(
    config: NodeConfigManifest,
    db_pool: Option<PgPool>,
    event_bus: Arc<EventBus>,
    iam_service: Option<Arc<dyn IdentityProvider>>,
) -> Result<()> {
    info!("RelayCoordinator role: starting relay-only boot path");

    // ── Secrets manager ─────────────────────────────────────────────────
    // The relay holds the OpenBao policy `transit/sign/edge-enrollment-token`
    // and uses the secret store to (a) sign edge enrollment tokens via
    // `IssueEnrollmentToken` and (b) verify node bootstrap challenges.
    let secrets_manager: Arc<
        aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager,
    > = match config
        .spec
        .secrets
        .as_ref()
        .and_then(|s| s.backend.as_ref())
    {
        Some(backend_cfg) => Arc::new(
            aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager::from_config(
                backend_cfg,
                event_bus.clone(),
            )
            .await
            .context("Failed to initialize OpenBao secrets manager for relay-coordinator")?,
        ),
        None => {
            tracing::warn!(
                    "No spec.secrets.backend configured on relay-coordinator; using in-memory secret store (development/testing only)"
                );
            Arc::new(
                    aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager::from_store(
                        Arc::new(aegis_orchestrator_core::infrastructure::secrets_manager::TestSecretStore::new()),
                        event_bus.clone(),
                    ),
                )
        }
    };

    // ── Cluster gRPC server (ADR-059, ADR-117) ──────────────────────────
    let pool = db_pool.ok_or_else(|| {
        anyhow::anyhow!(
            "RelayCoordinator role requires spec.database; the cluster repositories \
             (NodeRegistry, ChallengeRepo, EdgeDaemonRepo, EnrolmentTokenRepo) require \
             PostgreSQL persistence."
        )
    })?;

    let bind_addr = relay_bind_address(&config);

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

    let RelayCluster {
        handler,
        edge_runs,
        cluster_repo,
    } = build_relay_cluster(
        &config,
        &pool,
        &secrets_manager,
        &iam_service,
        &cluster_addr_str,
    );

    // Before the first daemon can connect.
    forget_own_streams(&config, &pool).await?;

    debug!(
        address = %cluster_addr,
        "RelayCoordinator: spawning cluster gRPC server (NodeClusterService only — no RemoteStorage, no ForwardExecution)"
    );

    let listener = TcpListener::bind(cluster_addr).await.with_context(|| {
        format!("Failed to bind the relay's cluster gRPC server to {cluster_addr}")
    })?;
    let readiness = relay_readiness(&pool);
    let tls = relay_cluster_tls(&config)?;
    let tls_enabled = tls.is_some();
    let server_handle = tokio::spawn(async move {
        info!(
            address = %cluster_addr,
            tls = tls_enabled,
            "RelayCoordinator gRPC server listening on {cluster_grpc_port}"
        );
        if let Err(e) = serve_relay_cluster(
            listener,
            handler,
            edge_runs,
            tls,
            readiness,
            RELAY_READINESS_INTERVAL,
            std::future::pending(),
        )
        .await
        {
            tracing::error!(error = %e, "RelayCoordinator gRPC server failed");
        }
    });

    // ADR-062: health sweeper for stale heartbeat detection (relay also
    // tracks edge daemon liveness).
    let stale_threshold = std::time::Duration::from_secs(
        config
            .spec
            .cluster
            .as_ref()
            .and_then(|c| c.stale_threshold_secs)
            .unwrap_or(90),
    );
    let sweep_interval = std::time::Duration::from_secs(
        config
            .spec
            .cluster
            .as_ref()
            .and_then(|c| c.sweep_interval_secs)
            .unwrap_or(30),
    );
    // Its only background loop, under the duty runner like every other
    // node's. The relay runs it alone (Solo): its lease joins with the
    // Relay Coordinator's own clustering (ADR-152 P5).
    let sweeper = Arc::new(
        aegis_orchestrator_core::application::cluster::HealthSweeper::new(
            cluster_repo,
            event_bus,
            stale_threshold,
        ),
    );
    let mut duty_runner = aegis_orchestrator_core::application::cluster::ClusterDutyRunner::new(
        aegis_orchestrator_core::application::cluster::DutyLeasing::Solo,
    );
    duty_runner.register(
        aegis_orchestrator_core::domain::cluster_membership::ClusterDutyName::CLUSTER_HEALTH_SWEEP,
        aegis_orchestrator_core::application::cluster::DutySchedule::every(sweep_interval),
        move |fence| {
            let sweeper = sweeper.clone();
            async move { sweeper.run_once(fence).await }
        },
    );
    let _duty_runner = duty_runner.spawn();

    info!(
        "RelayCoordinator role: skipping HTTP listener — gRPC NodeClusterService is the only \
         ingress. Idling on cluster gRPC server task."
    );

    // The cluster gRPC server task owns the lifetime of the process for
    // this role. Await it; if it exits, the relay exits.
    let _ = server_handle.await;

    Ok(())
}

/// The cluster member this relay records its streams as, when its settings
/// name one (ADR-152 D8).
fn relay_member(config: &NodeConfigManifest) -> Option<NodeId> {
    let cluster = config.spec.cluster.as_ref()?;
    let id = aegis_orchestrator_core::domain::node_config::resolve_env_value_optional(
        &cluster.membership.member_node_id,
    )?;
    NodeId::from_string(&id).ok()
}

/// Forget the streams an earlier process of this relay held. They ended with
/// it, and a process that was killed released none of them; an edge would
/// count as connected for as long as its record stayed.
pub(crate) async fn forget_own_streams(config: &NodeConfigManifest, pool: &PgPool) -> Result<()> {
    use aegis_orchestrator_core::infrastructure::edge::{EdgeStreamOwners, PgEdgeStreamOwners};

    let Some(member) = relay_member(config) else {
        return Ok(());
    };
    let forgotten = PgEdgeStreamOwners::new(pool.clone())
        .release_member(member)
        .await
        .context("could not forget the edge streams of this relay's earlier process")?;
    if forgotten > 0 {
        info!(%member, forgotten, "forgot the edge streams this relay's earlier process held");
    }
    Ok(())
}

/// The relay's `NodeClusterService` handler, wired to its PostgreSQL
/// repositories and secret store, and the cluster repository the health
/// sweeper reads.
pub(crate) struct RelayCluster {
    pub(crate) handler: NodeClusterServiceHandler,
    /// The streams of the runs on edge hosts (ADR-117, Update of 2026-12-23).
    pub(crate) edge_runs: EdgeRunRelay,
    pub(crate) cluster_repo:
        Arc<dyn aegis_orchestrator_core::domain::cluster::NodeClusterRepository>,
}

/// Build the relay coordinator's cluster service (ADR-059, ADR-117).
pub(crate) fn build_relay_cluster(
    config: &NodeConfigManifest,
    pool: &PgPool,
    secrets_manager: &SecretsManager,
    iam_service: &Option<Arc<dyn IdentityProvider>>,
    cluster_addr_str: &str,
) -> RelayCluster {
    let controller_node_id = NodeId(
        uuid::Uuid::parse_str(&config.spec.node.id).unwrap_or_else(|_| uuid::Uuid::new_v4()),
    );

    use aegis_orchestrator_core::application::cluster::{
        AttestNodeUseCase, ChallengeNodeUseCase, HeartbeatUseCase, PushConfigUseCase,
        RegisterNodeUseCase, RouteExecutionUseCase, SyncConfigUseCase,
    };
    use aegis_orchestrator_core::application::edge::enroll_edge::EnrollEdgeService;
    use aegis_orchestrator_core::infrastructure::cluster::{
        PgClusterEnrolmentTokenRepository, PgConfigLayerRepository, PgNodeChallengeRepository,
        PgNodeClusterRepository, PgNodeConfigVersions, PgNodeRegistryRepository,
        RoundRobinNodeRouter,
    };
    use aegis_orchestrator_core::infrastructure::edge::{
        EdgeConnectionRegistry, PgEdgeDaemonRepository, PgEnrollmentTokenRepository,
    };

    let cluster_repo: Arc<dyn aegis_orchestrator_core::domain::cluster::NodeClusterRepository> =
        Arc::new(PgNodeClusterRepository::new(pool.clone()));
    let challenge_repo: Arc<dyn aegis_orchestrator_core::domain::cluster::NodeChallengeRepository> =
        Arc::new(PgNodeChallengeRepository::new(pool.clone()));
    let cluster_enrolment_repo: Arc<
        dyn aegis_orchestrator_core::domain::cluster::ClusterEnrolmentTokenRepository,
    > = Arc::new(PgClusterEnrolmentTokenRepository::new(pool.clone()));

    // ADR-117: edge daemon registry — populated by `EnrollEdgeService` on
    // ChallengeNode (Edge role) and read by ConnectEdge / RotateEdgeKey /
    // the tenant `/v1/edge/*` REST surface. Constructed once and shared.
    let edge_repo: Arc<dyn aegis_orchestrator_core::domain::edge::EdgeDaemonRepository> =
        Arc::new(PgEdgeDaemonRepository::new(pool.clone()));

    // ADR-117: enrollment-token-redemption ledger; the JTI uniqueness gate
    // that prevents replayed edge bootstrap JWTs.
    let enrollment_token_repo: Arc<
        dyn aegis_orchestrator_core::domain::edge::EnrollmentTokenRepository,
    > = Arc::new(PgEnrollmentTokenRepository::new(pool.clone()));

    let registry_repo: Arc<dyn aegis_orchestrator_core::domain::cluster::NodeRegistryRepository> =
        Arc::new(PgNodeRegistryRepository::new(pool.clone()));
    let attest_uc = Arc::new(AttestNodeUseCase::new(
        challenge_repo.clone(),
        cluster_enrolment_repo.clone(),
        cluster_repo.clone(),
        registry_repo.clone(),
    ));

    // ADR-117: the relay holds the OpenBao policy
    // `transit/{sign,verify}/edge-enrollment-token` and is the canonical
    // edge-enrollment endpoint in the SaaS topology. The expected `iss`
    // claim on enrollment JWTs MUST equal the `issuer_url` minted by
    // `IssueEnrollmentToken` below — both flow from `spec.zaru.public_url`.
    let issuer_url = config
        .spec
        .zaru
        .as_ref()
        .and_then(|z| resolve_env_value(z.public_url.expose()).ok())
        .unwrap_or_else(|| "aegis-relay-coordinator".to_string());
    let register_uc = Arc::new(RegisterNodeUseCase::new(
        cluster_repo.clone(),
        registry_repo.clone(),
        controller_node_id,
    ));
    let heartbeat_uc = Arc::new(HeartbeatUseCase::new(cluster_repo.clone()));
    let router: Arc<dyn aegis_orchestrator_core::domain::cluster::NodeRouter> =
        Arc::new(RoundRobinNodeRouter::new());
    let route_uc = Arc::new(RouteExecutionUseCase::new(
        cluster_repo.clone(),
        router,
        controller_node_id,
    ));

    let config_layer_repo: Arc<
        dyn aegis_orchestrator_core::domain::cluster::ConfigLayerRepository,
    > = Arc::new(PgConfigLayerRepository::new(Arc::new(pool.clone())));
    let sync_config_uc = Arc::new(SyncConfigUseCase::new(Arc::new(PgNodeConfigVersions::new(
        pool.clone(),
    ))));
    let push_config_uc = Arc::new(PushConfigUseCase::new(config_layer_repo));

    // ADR-117: edge enrollment service — verifies the bootstrap JWT,
    // atomically redeems its `jti`, and persists the EdgeDaemon row.
    // Wired into ChallengeNodeUseCase so that ChallengeNode(role=Edge) on
    // the relay actually populates `edge_daemons` instead of erroring with
    // "Edge enrollment not enabled on this controller". Uses the same
    // `EDGE_ENROLLMENT_SIGNING_KEY` Transit key as the issuer below — the
    // relay's AppRole policy grants both `transit/sign/...` and
    // `transit/verify/...` on this key.
    let enroll_edge_service = Arc::new(EnrollEdgeService::new(
        edge_repo.clone(),
        enrollment_token_repo.clone(),
        secrets_manager.secret_store(),
        aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
        issuer_url.clone(),
    ));
    // Opens every node RPC's envelope, ConnectEdge's Hello included.
    let envelope_verifier = Arc::new(
        aegis_orchestrator_core::infrastructure::cluster::NodeEnvelopeVerifier::new(
            secrets_manager.secret_store(),
            aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
        ),
    );
    let challenge_uc = Arc::new(
        ChallengeNodeUseCase::new(
            challenge_repo.clone(),
            cluster_repo.clone(),
            registry_repo.clone(),
            secrets_manager.secret_store(),
            aegis_orchestrator_core::application::edge::issue_enrollment_token::EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
        )
        .with_enroll_edge_service(enroll_edge_service),
    );

    // ADR-117: ForwardExecution is intentionally absent on the relay — the
    // relay does not host agent execution and never dispatches forwarded
    // executions. Calling the RPC against this node returns
    // FailedPrecondition with an explanatory message.
    let mut handler = NodeClusterServiceHandler::new(
        attest_uc,
        challenge_uc,
        register_uc,
        heartbeat_uc,
        route_uc,
        None,
        sync_config_uc,
        push_config_uc,
        cluster_repo.clone(),
        envelope_verifier.clone(),
    );

    // ADR-061: a member no operator has approved calls no edge through here.
    handler = handler.with_admission(Arc::new(
        aegis_orchestrator_core::infrastructure::cluster::PgNodeAdmissionRepository::new(
            pool.clone(),
        ),
    ));

    // ── Edge services + IssueEnrollmentToken (ADR-117) ──────────────────
    use aegis_orchestrator_core::application::edge::connect_edge::ConnectEdgeService;
    use aegis_orchestrator_core::application::edge::issue_enrollment_token::{
        IssueEnrollmentToken, EDGE_ENROLLMENT_SIGNING_KEY,
    };
    use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;

    let conn_registry = EdgeConnectionRegistry::new();
    let mut connect_edge = ConnectEdgeService::new(
        edge_repo.clone(),
        conn_registry.clone(),
        envelope_verifier.clone(),
    );
    // A production cluster member's replica records each stream it holds as
    // that member's (ADR-152 D8), so an execution on any member reaches the
    // edge through this replica.
    let member = relay_member(config);
    if let Some(member) = member {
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
    // This member's core collects the streams of its runs here. A relay that
    // names no member has nobody to give them to, and refuses them.
    let edge_runs = EdgeRunRelay::new(
        aegis_orchestrator_core::infrastructure::edge::service_tickets::EnrolledHosts::new(
            edge_repo.clone(),
        ),
        envelope_verifier,
        Arc::new(
            aegis_orchestrator_core::infrastructure::cluster::ClusterNodeKeys(cluster_repo.clone()),
        ),
        member,
        aegis_orchestrator_core::infrastructure::edge::service_runs::LOOK_EVERY,
    );
    // InvokeEdgeTool from this member's core runs on the streams this
    // replica holds (ADR-152 D8).
    handler = handler.with_edge_dispatch(Arc::new(
        aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService::new(
            edge_repo.clone(),
            conn_registry.clone(),
        ),
    ));
    // zaru ITEM-1864 (Q-79): core seals every edge command, and this relay
    // holds no key. An edge that enrols here pins the keys core publishes at
    // the SEAL issuer's origin, `spec.workload_identity.api_origin`, which
    // has to be core's own.
    match crate::daemon::server::seal_token_issuer_name(&config.spec) {
        Ok(issuer) if issuer.starts_with("https://") => {
            handler = handler.with_controller_keys(Arc::new(
                aegis_orchestrator_core::infrastructure::edge::PublishedControllerKeys::new(
                    issuer,
                    Arc::new(
                        aegis_orchestrator_core::infrastructure::workload_identity_jwks::GuardedJwksFetcher::new(),
                    ),
                ),
            ));
        }
        _ => tracing::error!(
            "spec.workload_identity.api_origin names no https origin; an edge that enrols here \
             pins no controller keys and refuses every command"
        ),
    }
    let rotate_edge_key_service = Arc::new(RotateEdgeKeyService::with_default_ttl(
        edge_repo.clone(),
        secrets_manager.secret_store(),
        EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
    ));
    handler = handler.with_edge_services(connect_edge_service, rotate_edge_key_service);

    let cluster_public_endpoint = config
        .spec
        .cluster
        .as_ref()
        .and_then(|c| c.ingress.as_ref())
        .and_then(|i| resolve_env_value(i.public_endpoint.expose()).ok())
        .unwrap_or_else(|| cluster_addr_str.to_string());
    let local_signer = Arc::new(IssueEnrollmentToken::new(
        secrets_manager.secret_store(),
        issuer_url,
        cluster_public_endpoint,
        EDGE_ENROLLMENT_SIGNING_KEY.to_string(),
    ));
    let cluster_grpc_auth = match (iam_service, config.spec.grpc_auth.clone()) {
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
    // ADR-111: a team owner or member issues enrollment tokens in the team
    // tenant the core forwards, not silently in their own. The relay hears
    // no team event of the core's, so it remembers no membership or status;
    // the core audited the switch, so nothing listens on this bus.
    let team_entry =
        aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState {
            team_repo: Some(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository::new(
                    pool.clone(),
                ),
            )),
            membership_repo: Some(Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository::new(
                    pool.clone(),
                ),
            )),
            event_bus: Arc::new(EventBus::new(16)),
            team_access: Arc::new(
                aegis_orchestrator_core::application::request_context_cache::TeamAccessCache::new(
                    std::time::Duration::ZERO,
                ),
            ),
            // The relay serves gRPC: its interceptor holds the registry, below.
            tenant_repo: None,
        };
    // ADR-056: the core names the tenant on every call it forwards, an
    // administrator's own included; it is looked up in the database the
    // relay shares with it.
    let cluster_grpc_auth = cluster_grpc_auth.map(|auth| {
        auth.with_team_access(team_entry).with_tenants(Arc::new(
            aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository::new(
                pool.clone(),
            ),
        ))
    });
    handler = handler.with_issue_enrollment_token(
        local_signer,
        cluster_grpc_auth,
        Some(Arc::new(
            aegis_orchestrator_core::infrastructure::edge::PgEnrollmentIssueLog::new(pool.clone()),
        )),
    );

    RelayCluster {
        handler,
        edge_runs,
        cluster_repo,
    }
}

/// How long the relay's readiness waits for `SELECT 1`.
const RELAY_DATABASE_READINESS_TIMEOUT: Duration = Duration::from_secs(3);

/// What the relay needs in order to serve: its PostgreSQL database, which
/// every `NodeClusterService` RPC it hosts reads or writes. OpenBao is not
/// re-probed: the relay authenticates to it at boot and does not start if it
/// cannot (`SecretsManager::from_config`).
/// The address the relay's cluster gRPC listener binds: `spec.network`'s
/// `bind_address`, which validation refuses off loopback without TLS or
/// `allow_insecure_bind`, else loopback (ADR-059 CLAUSE-1033: every listener
/// binds 127.0.0.1 by default, the cluster gRPC listener included;
/// aegis-architecture ITEM-24).
pub(crate) fn relay_bind_address(config: &NodeConfigManifest) -> &str {
    config
        .spec
        .network
        .as_ref()
        .map(|n| n.bind_address.as_str())
        .unwrap_or("127.0.0.1")
}

pub(crate) fn relay_readiness(pool: &PgPool) -> Vec<ReadinessCheck> {
    vec![postgres_readiness(
        pool.clone(),
        RELAY_DATABASE_READINESS_TIMEOUT,
    )]
}

/// How often the relay re-evaluates its readiness; the pod's readiness probe
/// runs every 10 s.
const RELAY_READINESS_INTERVAL: Duration = Duration::from_secs(10);

/// The TLS the relay's cluster listener serves under: `spec.network.tls`'s
/// pair when it is set, so a relay bound beyond loopback on the strength of
/// `tls` (ADR-059 CLAUSE-1033) is not plaintext (aegis-architecture
/// ITEM-191); `None` without it.
pub(crate) fn relay_cluster_tls(config: &NodeConfigManifest) -> Result<Option<ServerTlsConfig>> {
    network_server_tls(
        config
            .spec
            .network
            .as_ref()
            .and_then(|network| network.tls.as_ref()),
    )
    .context("loading the relay's spec.network.tls")
}

/// Serve the relay's cluster gRPC server on `listener` until `shutdown`,
/// under `tls` when given, re-evaluating `readiness` every
/// `readiness_interval`.
pub(crate) async fn serve_relay_cluster(
    listener: TcpListener,
    handler: NodeClusterServiceHandler,
    edge_runs: EdgeRunRelay,
    tls: Option<ServerTlsConfig>,
    readiness: Vec<ReadinessCheck>,
    readiness_interval: Duration,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), tonic::transport::Error> {
    let mut builder = tonic::transport::Server::builder();
    if let Some(tls) = tls {
        builder = builder.tls_config(tls)?;
    }
    let cluster_server = NodeClusterServiceServer::new(handler);
    let (health, health_server) = GrpcHealth::new(&[service_name(&cluster_server)]).await;
    let monitor = health.spawn_monitor(readiness, readiness_interval);
    let result = builder
        .add_service(health_server)
        .add_service(cluster_server)
        .add_service(EdgeRunNetworkServer::new(edge_runs))
        .serve_with_incoming_shutdown(
            TcpIncoming::from(listener).with_nodelay(Some(true)),
            shutdown,
        )
        .await;
    monitor.abort();
    result
}

#[cfg(test)]
#[path = "relay_enrollment_record_tests.rs"]
mod enrollment_record_tests;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use aegis_orchestrator_core::domain::iam::AegisRole;
    use aegis_orchestrator_core::domain::node_config::{
        GrpcAuthConfig, NodeConfigManifest, NodeRole,
    };
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::node_cluster_service_server::{
        NodeClusterService, SERVICE_NAME as NODE_CLUSTER_SERVICE,
    };
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::IssueEnrollmentTokenRequest;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use aegis_orchestrator_core::presentation::grpc::auth_interceptor::{
        validate_grpc_request, GrpcIamAuthInterceptor,
    };
    use aegis_orchestrator_core::presentation::grpc::health::tonic_health::pb::{
        health_check_response::ServingStatus, health_client::HealthClient, HealthCheckRequest,
    };
    use aegis_orchestrator_core::presentation::grpc::health::{readiness_check, ReadinessCheck};
    use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
    use tonic::transport::{Certificate, Channel, ClientTlsConfig};

    use super::{build_relay_cluster, relay_readiness, serve_relay_cluster, RelayCluster};
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, service_account,
    };

    /// A gRPC request carrying `token` as its bearer.
    fn with_bearer<T>(token: &str, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().expect("a header value"),
        );
        request
    }

    /// No gRPC method takes a connected app's token, whichever method it is;
    /// a person's own session and a service account are taken as before.
    #[tokio::test]
    async fn no_grpc_method_takes_a_connected_apps_token() {
        let interceptor = GrpcIamAuthInterceptor::new(
            identity_provider(&[
                (
                    "app",
                    consumer("person-1"),
                    "openid zaru-mcp offline_access",
                ),
                ("person", consumer("person-1"), "openid agent:list"),
                ("service", service_account(), "agent:execute"),
            ]),
            &GrpcAuthConfig {
                enabled: true,
                exempt_methods: vec![],
            },
        );
        for method in [
            "/aegis.runtime.v1.AegisRuntime/SearchAgents",
            "/aegis.runtime.v1.AegisRuntime/StoreCortexPattern",
            "/aegis.cluster.v1.NodeClusterService/IssueEnrollmentToken",
        ] {
            let refused = validate_grpc_request(&interceptor, &with_bearer("app", ()), method)
                .await
                .err()
                .unwrap_or_else(|| panic!("{method} took a connected app's token"));
            assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{method}");
            assert!(refused.message().contains("connected app"), "{refused}");
            for token in ["person", "service"] {
                assert!(
                    validate_grpc_request(&interceptor, &with_bearer(token, ()), method)
                        .await
                        .is_ok(),
                    "{method} refused {token}"
                );
            }
        }
    }

    /// A database of a test's own on the test PostgreSQL, with every
    /// migration applied.
    struct OwnDatabase {
        server: PgPool,
        name: String,
        pool: PgPool,
    }

    impl OwnDatabase {
        /// `None` where `AEGIS_TEST_POSTGRES_URL` names no server, and the
        /// test says it was skipped; CI sets it, and there it must be set.
        async fn create() -> Option<Self> {
            let url = match std::env::var("AEGIS_TEST_POSTGRES_URL") {
                Ok(url) if !url.is_empty() => url,
                _ if std::env::var_os("CI").is_some() => panic!(
                    "AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL"
                ),
                _ => {
                    eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
                    return None;
                }
            };
            let server = PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .expect("connect to the test PostgreSQL");
            let name = format!("aegis_relay_{}", uuid::Uuid::new_v4().simple());
            sqlx::query(&format!("CREATE DATABASE {name}"))
                .execute(&server)
                .await
                .expect("create the test database");
            let options = url
                .parse::<PgConnectOptions>()
                .expect("the test PostgreSQL URL parses")
                .database(&name);
            let pool = PgPoolOptions::new()
                .max_connections(2)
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

    /// Adding a machine with a bearer token takes `node:register`, through
    /// the handler the relay builds; a token without it is told what to do.
    /// Against a real PostgreSQL: whether the person's workspace may act is
    /// read there before their token's scope.
    #[tokio::test]
    async fn a_bearer_adds_a_machine_only_with_the_scope_for_it() {
        let Some(database) = OwnDatabase::create().await else {
            return;
        };
        let secrets_manager = SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        );
        let RelayCluster { handler, .. } = build_relay_cluster(
            &NodeConfigManifest::default(),
            &database.pool,
            &secrets_manager,
            &Some(identity_provider(&[
                ("person", consumer("person-1"), "openid agent:list"),
                (
                    "operator",
                    operator(AegisRole::Admin),
                    "openid node:register",
                ),
            ])),
            "127.0.0.1:0",
        );
        let ask = |token| {
            with_bearer(
                token,
                IssueEnrollmentTokenRequest {
                    issued_to: "web-1".to_string(),
                },
            )
        };

        let refused = handler
            .issue_enrollment_token(ask("person"))
            .await
            .expect_err("a token without the scope adds no machine");
        // With the scope the call reaches the signer, where it ends here: the
        // test store's signature is not in the form the issuer reads.
        let reached = handler
            .issue_enrollment_token(ask("operator"))
            .await
            .expect_err("the test store cannot sign an enrollment token");
        database.remove().await;

        assert_eq!(refused.code(), tonic::Code::PermissionDenied);
        assert!(refused.message().contains("node:register"), "{refused}");
        assert_eq!(reached.code(), tonic::Code::Internal, "{reached}");
        assert!(reached.message().contains("request id"), "{reached}");
    }

    /// The relay's handler over `pool`, for an administrator holding
    /// `node:register` under the bearer `admin`.
    fn relay_for_an_administrator(pool: &PgPool) -> RelayCluster {
        let secrets_manager = SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        );
        build_relay_cluster(
            &NodeConfigManifest::default(),
            pool,
            &secrets_manager,
            &Some(identity_provider(&[(
                "admin",
                operator(AegisRole::Admin),
                "openid node:register",
            )])),
            "127.0.0.1:0",
        )
    }

    /// The administrator's request as the core forwards it: their bearer, and
    /// the tenant always named in `x-aegis-tenant`.
    fn forwarded_for(tenant: &str) -> tonic::Request<IssueEnrollmentTokenRequest> {
        let mut request = with_bearer(
            "admin",
            IssueEnrollmentTokenRequest {
                issued_to: "web-1".to_string(),
            },
        );
        request
            .metadata_mut()
            .insert("x-aegis-tenant", tenant.parse().expect("a header value"));
        request
    }

    /// ADR-056 §Admin Cross-Tenant Access: an administrator issues an
    /// enrollment token through the relay in their own tenant and in another
    /// active one. Against a real PostgreSQL: CI sets
    /// `AEGIS_TEST_POSTGRES_URL`; elsewhere the test says it was skipped.
    #[tokio::test]
    async fn an_administrator_issues_an_enrollment_token_through_the_relay_in_an_active_tenant() {
        let Some(database) = OwnDatabase::create().await else {
            return;
        };
        for (slug, status) in [("acme", "active"), ("paused", "suspended")] {
            sqlx::query(
                "INSERT INTO tenants (slug, display_name, status, keycloak_realm, openbao_namespace) \
                 VALUES ($1, $1, $2, $1, $1)",
            )
            .bind(slug)
            .bind(status)
            .execute(&database.pool)
            .await
            .expect("insert the tenant");
        }

        let RelayCluster { handler, .. } = relay_for_an_administrator(&database.pool);
        let mut answers = Vec::new();
        for tenant in ["aegis-system", "acme", "paused", "nobody"] {
            let answer = handler
                .issue_enrollment_token(forwarded_for(tenant))
                .await
                .expect_err("the test store cannot sign an enrollment token");
            answers.push((tenant, answer));
        }
        database.remove().await;

        for (tenant, answer) in answers {
            if ["aegis-system", "acme"].contains(&tenant) {
                // The call reaches the signer, where it ends here: the test
                // store's signature is not in the form the issuer reads.
                assert_eq!(answer.code(), tonic::Code::Internal, "{tenant}: {answer}");
                assert!(
                    answer.message().contains("request id"),
                    "{tenant}: {answer}"
                );
            } else {
                assert_eq!(
                    answer.code(),
                    tonic::Code::InvalidArgument,
                    "{tenant}: {answer}"
                );
            }
        }
    }

    /// The relay looks the tenant up in its own database, and says so when
    /// that cannot be read.
    #[tokio::test]
    async fn the_relay_looks_up_the_tenant_an_administrator_names() {
        let RelayCluster { handler, .. } = relay_for_an_administrator(&unreachable_pool());
        let answer = handler
            .issue_enrollment_token(forwarded_for("aegis-system"))
            .await
            .expect_err("the relay's database cannot be reached");
        assert_eq!(answer.code(), tonic::Code::Internal, "{answer}");
        assert!(
            answer.message().contains("tenant could not be looked up"),
            "{answer}"
        );
    }

    /// The overall server, as `grpc_health_probe -addr=…` asks without `-service`.
    const OVERALL: &str = "";

    /// aegis-architecture ITEM-24 (ADR-059 CLAUSE-1033): with no
    /// `spec.network` the relay's cluster listener binds loopback, never
    /// every interface; a plaintext listener on 0.0.0.0 is only ever bound
    /// when the operator wrote it (and `allow_insecure_bind`, which
    /// validation requires for it).
    #[test]
    fn the_relays_cluster_listener_binds_loopback_without_a_network_block() {
        let config = NodeConfigManifest::default();
        assert!(config.spec.network.is_none());
        assert_eq!(super::relay_bind_address(&config), "127.0.0.1");
    }

    /// The production relay manifest's shape (`aegis-platform-deployment`,
    /// `podman/pods/relay-coordinator/aegis-config.yaml`) with `spec.network`
    /// binding `bind_address`, and `allow_insecure_bind` when given.
    fn relay_manifest_binding(
        bind_address: &str,
        allow_insecure_bind: Option<bool>,
    ) -> NodeConfigManifest {
        let allow_insecure_bind = allow_insecure_bind
            .map(|allow| format!("\n    allow_insecure_bind: {allow}"))
            .unwrap_or_default();
        let yaml = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "aegis-relay-coordinator-1"
  version: "1.0.0"
spec:
  node:
    id: "aegis-relay-coordinator-1"
    type: "orchestrator"
  cluster:
    role: "relay-coordinator"
    cluster_grpc_port: 50056
    ingress:
      public_endpoint: "https://relay.myzaru.com"
  network:
    bind_address: "{bind_address}"{allow_insecure_bind}
"#
        );
        serde_yaml::from_str(&yaml).expect("the relay manifest parses")
    }

    /// aegis-architecture ITEM-24 (ADR-059 CLAUSE-1033): a relay whose
    /// `spec.network` binds a non-loopback address with neither `tls` nor
    /// `allow_insecure_bind: true` does not start. `start_daemon` validates
    /// the manifest before it dispatches to `run_relay_coordinator`, so this
    /// refusal is the relay's startup error and its cluster gRPC listener is
    /// never bound.
    #[test]
    fn the_relay_refuses_a_non_loopback_bind_without_tls_or_allow_insecure_bind() {
        for allow_insecure_bind in [None, Some(false)] {
            let config = relay_manifest_binding("0.0.0.0", allow_insecure_bind);
            assert!(matches!(
                config.spec.cluster.as_ref().map(|c| c.role),
                Some(NodeRole::RelayCoordinator)
            ));
            let err = config.validate().expect_err(
                "a relay bound to 0.0.0.0 without TLS or allow_insecure_bind must not start",
            );
            let message = format!("{err}");
            assert!(
                message.contains("spec.network.bind_address '0.0.0.0' is non-loopback"),
                "allow_insecure_bind {allow_insecure_bind:?}: unexpected error: {message}"
            );
        }
    }

    /// The relay binds a non-loopback address only when the operator wrote it
    /// and acknowledged it with `allow_insecure_bind: true` (TLS terminated
    /// upstream, as the production relay pod declares); a loopback bind needs
    /// no acknowledgement.
    #[test]
    fn the_relay_binds_a_non_loopback_address_only_when_acknowledged() {
        let config = relay_manifest_binding("0.0.0.0", Some(true));
        config
            .validate()
            .expect("an acknowledged non-loopback relay bind validates");
        assert_eq!(super::relay_bind_address(&config), "0.0.0.0");

        let config = relay_manifest_binding("127.0.0.1", None);
        config.validate().expect("a loopback relay bind validates");
        assert_eq!(super::relay_bind_address(&config), "127.0.0.1");
    }

    /// A test CA and the leaf it signed for 127.0.0.1 (both valid to 2126),
    /// standing in for an operator's `spec.network.tls` pair.
    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBpDCCAUmgAwIBAgIURwmkUZLvxNfZOHacuuKfVWlvjEIwCgYIKoZIzj0EAwIw
HjEcMBoGA1UEAwwTYWVnaXMtcmVsYXktdGVzdC1jYTAgFw0yNjEyMjIxODU3NDVa
GA8yMTI2MTEyODE4NTc0NVowHjEcMBoGA1UEAwwTYWVnaXMtcmVsYXktdGVzdC1j
YTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABFoA03jjN3Xx+cowP675CNSKLPpm
NF9c9H+bYjBfj8mPZNmKVFjTIKs2OpOHrJIT81GKQERFL73xmGesMiJsBZ6jYzBh
MB0GA1UdDgQWBBQ9Rgrelztf5kD8nQsxPFjf3yrBITAfBgNVHSMEGDAWgBQ9Rgre
lztf5kD8nQsxPFjf3yrBITAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIB
BjAKBggqhkjOPQQDAgNJADBGAiEAoJ3kM1uUezzHUiv25VZ+p9O86pcZaWe5hA06
Lgt2GZcCIQDIbLau7xmMhz3DZWzAy8rJhK4hJTeWBkfIUNiuatRLBw==
-----END CERTIFICATE-----
";
    const TEST_LEAF_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBxDCCAWugAwIBAgIUXerC9vXbC1O5IyuIM/aRtdQvIZswCgYIKoZIzj0EAwIw
HjEcMBoGA1UEAwwTYWVnaXMtcmVsYXktdGVzdC1jYTAgFw0yNjEyMjIxODU3NDVa
GA8yMTI2MTEyODE4NTc0NVowGzEZMBcGA1UEAwwQYWVnaXMtcmVsYXktdGVzdDBZ
MBMGByqGSM49AgEGCCqGSM49AwEHA0IABMn3HNWSz+3hqyoFWrqcfYBVsYpBXna9
0PnLwDYohYzjL5E0XF4FK/jGQH19HzCsC2tDXN7bOXkoGjDzohiIXI+jgYcwgYQw
DwYDVR0RBAgwBocEfwAAATAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDAT
BgNVHSUEDDAKBggrBgEFBQcDATAdBgNVHQ4EFgQU7cvGBPuuOTtriUWL0P2NRSCa
528wHwYDVR0jBBgwFoAUPUYK3pc7X+ZA/J0LMTxY398qwSEwCgYIKoZIzj0EAwID
RwAwRAIgCW7Wu0v9FXPiW5m4OP8j0n6SqPg/U5h2PgG/2QVcomICIGhf05kU2ZM7
wyuNPyJP8AU+FXS6uN9BM81Ds2lhhR8Y
-----END CERTIFICATE-----
";
    const TEST_LEAF_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgytSfRdqJxLnFVisR
RIm5Yx3QvimYUfZa3yaZJ+QThFihRANCAATJ9xzVks/t4asqBVq6nH2AVbGKQV52
vdD5y8A2KIWM4y+RNFxeBSv4xkB9fR8wrAtrQ1ze2zl5KBow86IYiFyP
-----END PRIVATE KEY-----
";

    /// aegis-architecture ITEM-191 (ADR-059 CLAUSE-1033): with
    /// `spec.network.tls` set, the relay's cluster listener serves TLS with
    /// that certificate. A client trusting its CA is served over https, and a
    /// plaintext client is not. The listener used to serve plaintext
    /// whatever `tls` said.
    #[tokio::test]
    async fn the_relays_cluster_listener_serves_tls_when_network_tls_is_set() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let cert_path = dir.path().join("relay.crt");
        let key_path = dir.path().join("relay.key");
        std::fs::write(&cert_path, TEST_LEAF_PEM).expect("write the certificate");
        std::fs::write(&key_path, TEST_LEAF_KEY_PEM).expect("write the key");
        let yaml = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "aegis-relay-coordinator-1"
  version: "1.0.0"
spec:
  node:
    id: "aegis-relay-coordinator-1"
    type: "orchestrator"
  cluster:
    role: "relay-coordinator"
    cluster_grpc_port: 50056
    ingress:
      public_endpoint: "https://relay.myzaru.com"
  network:
    bind_address: "0.0.0.0"
    tls:
      cert_path: "{}"
      key_path: "{}"
"#,
            cert_path.display(),
            key_path.display()
        );
        let config: NodeConfigManifest =
            serde_yaml::from_str(&yaml).expect("the relay manifest parses");
        let tls = super::relay_cluster_tls(&config)
            .expect("the relay's spec.network.tls pair loads")
            .expect("spec.network.tls is set, so the cluster listener serves TLS");

        let pool = unreachable_pool();
        let secrets_manager = SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        );
        let RelayCluster {
            handler, edge_runs, ..
        } = build_relay_cluster(&config, &pool, &secrets_manager, &None, "127.0.0.1:0");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let addr = listener.local_addr().expect("local_addr");
        let (_shutdown, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve_relay_cluster(
            listener,
            handler,
            edge_runs,
            Some(tls),
            relay_readiness(&pool),
            Duration::from_millis(25),
            async {
                let _ = rx.await;
            },
        ));

        let channel = Channel::from_shared(format!("https://{addr}"))
            .expect("valid URI")
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(TEST_CA_PEM)))
            .expect("client TLS")
            .connect()
            .await
            .expect("a client trusting the relay's CA connects over TLS");
        wait_for_status(
            &mut HealthClient::new(channel),
            OVERALL,
            ServingStatus::Serving,
        )
        .await
        .expect("the relay answers over TLS");

        let plaintext_served = match Channel::from_shared(format!("http://{addr}"))
            .expect("valid URI")
            .connect()
            .await
        {
            Err(_) => false,
            Ok(channel) => HealthClient::new(channel)
                .check(HealthCheckRequest {
                    service: String::new(),
                })
                .await
                .is_ok(),
        };
        assert!(
            !plaintext_served,
            "a relay with spec.network.tls must not serve a plaintext client"
        );
    }

    /// A pool that never connects until used, to a host under the reserved
    /// `.invalid` domain: every query fails at once.
    fn unreachable_pool() -> PgPool {
        PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(1))
            .connect_lazy("postgres://aegis@aegis-health-test.invalid:5432/aegis")
            .expect("a well-formed URL builds a lazy pool")
    }

    /// Start the relay's real cluster gRPC server — the handler the relay
    /// builds, served by the function the relay serves it with — on an
    /// ephemeral loopback port. Returns a health client and the shutdown
    /// sender.
    async fn start_relay(
        pool: &PgPool,
        readiness: Vec<ReadinessCheck>,
    ) -> (HealthClient<Channel>, tokio::sync::oneshot::Sender<()>) {
        let config = NodeConfigManifest::default();
        let secrets_manager = SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        );
        let RelayCluster {
            handler, edge_runs, ..
        } = build_relay_cluster(&config, pool, &secrets_manager, &None, "127.0.0.1:0");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let addr = listener.local_addr().expect("local_addr");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve_relay_cluster(
            listener,
            handler,
            edge_runs,
            None,
            readiness,
            Duration::from_millis(25),
            async {
                let _ = rx.await;
            },
        ));
        let channel = Channel::from_shared(format!("http://{addr}"))
            .expect("valid URI")
            .connect()
            .await
            .expect("connect to the relay's cluster server");
        (HealthClient::new(channel), tx)
    }

    /// Ask for `service`'s status until it is `expected` or 10 s pass.
    /// Fails at once, naming the cause, if the health service is absent.
    async fn wait_for_status(
        client: &mut HealthClient<Channel>,
        service: &str,
        expected: ServingStatus,
    ) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let status = client
                .check(HealthCheckRequest {
                    service: service.to_string(),
                })
                .await
                .map_err(|e| {
                    format!(
                        "the relay's cluster gRPC server does not implement \
                         grpc.health.v1.Health (service {service:?}): {e}"
                    )
                })?
                .into_inner()
                .status;
            if status == expected as i32 {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "service {service:?} reported status {status}, expected {expected:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The pod probes `grpc_health_probe -addr=localhost:50056`, the overall
    /// name, for liveness. With the relay's database unreachable the process
    /// is still up: the overall name must answer SERVING, the relay's
    /// NodeClusterService must answer NOT_SERVING (what a readiness probe
    /// asks with `-service`), and an unknown service name NOT_FOUND.
    #[tokio::test]
    async fn relay_server_health_separates_the_process_from_its_database() {
        let pool = unreachable_pool();
        let (mut client, _shutdown) = start_relay(&pool, relay_readiness(&pool)).await;
        let mut failures = Vec::new();
        for (service, expected) in [
            (NODE_CLUSTER_SERVICE, ServingStatus::NotServing),
            (OVERALL, ServingStatus::Serving),
        ] {
            if let Err(e) = wait_for_status(&mut client, service, expected).await {
                failures.push(e);
            }
        }
        match client
            .check(HealthCheckRequest {
                service: "aegis.no.such.Service".to_string(),
            })
            .await
        {
            Err(status) if status.code() == tonic::Code::NotFound => {}
            other => failures.push(format!(
                "an unknown service name answered {other:?}, expected NOT_FOUND"
            )),
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// NodeClusterService follows its dependency — SERVING, NOT_SERVING,
    /// SERVING — while the overall name stays SERVING throughout.
    #[tokio::test]
    async fn relay_service_health_follows_its_dependency_while_the_process_stays_serving() {
        let pool = unreachable_pool();
        let up = Arc::new(AtomicBool::new(true));
        let check_up = up.clone();
        let readiness: Vec<ReadinessCheck> = vec![readiness_check(move || {
            let up = check_up.load(Ordering::SeqCst);
            async move { up }
        })];
        let (mut client, _shutdown) = start_relay(&pool, readiness).await;
        let mut failures = Vec::new();
        for (phase, dependency_up, expected) in [
            ("dependency up", true, ServingStatus::Serving),
            ("dependency down", false, ServingStatus::NotServing),
            ("dependency back", true, ServingStatus::Serving),
        ] {
            up.store(dependency_up, Ordering::SeqCst);
            for (service, want) in [
                (NODE_CLUSTER_SERVICE, expected),
                (OVERALL, ServingStatus::Serving),
            ] {
                if let Err(e) = wait_for_status(&mut client, service, want).await {
                    failures.push(format!("{phase}: {e}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Regression for the relay-coordinator startup crash-loop. Previously
    /// `cli/src/daemon/server.rs:631` hard-required `spec.storage` for every
    /// role and panicked when the relay's config (no storage block) was
    /// loaded. The fix dispatches the RelayCoordinator role to this
    /// self-contained boot path before storage init is reached. This test
    /// verifies the dispatch predicate: the canonical relay manifest (no
    /// `spec.storage`) parses, and the role gate that drives dispatch in
    /// `start_daemon` evaluates to true.
    #[test]
    fn relay_coordinator_dispatch_gate_matches_role_with_no_storage() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "aegis-relay-coordinator-1"
  version: "1.0.0"
spec:
  node:
    id: "aegis-relay-coordinator-1"
    type: "orchestrator"
  cluster:
    enabled: true
    role: "relay-coordinator"
    cluster_grpc_port: 50056
    ingress:
      public_endpoint: "https://relay.myzaru.com"
"#;
        let manifest: NodeConfigManifest = serde_yaml::from_str(yaml).expect("parse");
        // Replicates the dispatch predicate in `start_daemon`.
        let is_relay = matches!(
            manifest.spec.cluster.as_ref().map(|c| c.role),
            Some(NodeRole::RelayCoordinator)
        );
        assert!(
            is_relay,
            "RelayCoordinator role must trigger relay dispatch"
        );
        assert!(
            manifest.spec.storage.is_none(),
            "relay manifest must have no spec.storage block — the relay's boot \
             path skips volume/FSAL infrastructure entirely"
        );
    }

    /// Negative gate: a Controller config does NOT trigger relay dispatch.
    /// This preserves the existing storage-required safety guarantee for
    /// execution-hosting roles (Controller / Worker / Hybrid).
    #[test]
    fn controller_role_does_not_trigger_relay_dispatch() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "aegis-controller-1"
  version: "1.0.0"
spec:
  node:
    id: "aegis-controller-1"
    type: "orchestrator"
  cluster:
    enabled: true
    role: "controller"
    cluster_grpc_port: 50056
    controller:
      endpoint: "controller.example.com:50056"
"#;
        let manifest: NodeConfigManifest = serde_yaml::from_str(yaml).expect("parse");
        let is_relay = matches!(
            manifest.spec.cluster.as_ref().map(|c| c.role),
            Some(NodeRole::RelayCoordinator)
        );
        assert!(
            !is_relay,
            "Controller role must take the full daemon boot path (storage required)"
        );
    }
}
