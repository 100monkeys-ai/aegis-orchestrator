// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! HTTP router: assembles all routes from handler modules.

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, post, put};
use axum::{middleware, Router};

use aegis_orchestrator_core::presentation::webhook_guard::MAX_WEBHOOK_BODY_BYTES;

use aegis_orchestrator_core::application::person_tier::PersonTiers;
use aegis_orchestrator_core::domain::iam::IdentityProvider;

use crate::daemon::api_key_identity::lookup_from_repo;
use crate::daemon::handlers::admin::{
    admin_rate_limit_router, get_user_rate_limit_usage_handler, AdminRateLimitState,
    RateLimitOverrideStore,
};
use crate::daemon::handlers::agents::{
    deploy_agent_handler, execute_agent_handler, get_agent_handler, list_agent_versions_handler,
    list_agents_handler, lookup_agent_handler, set_agent_status_handler,
    stream_agent_events_handler, update_agent_handler, update_agent_scope_handler,
};
use crate::daemon::handlers::api_keys::{
    create_api_key_handler, list_api_keys_handler, revoke_api_key_handler, update_api_key_handler,
    validate_api_key_handler,
};
use crate::daemon::handlers::billing::{
    change_tier_handler, create_checkout_handler, create_portal_handler, get_subscription_handler,
    list_invoices_handler, list_prices_handler, preview_tier_change_handler, update_seats_handler,
};
use crate::daemon::handlers::billing_time_limit::within_time_limit;
use crate::daemon::handlers::canvas::{canvas_router, CanvasState};
use crate::daemon::handlers::cluster::{
    cluster_metrics_handler, cluster_nodes_handler, cluster_overview_handler,
    cluster_status_handler,
};
use crate::daemon::handlers::colony::{
    accept_invitation, cancel_invitation, create_invitation, create_team, delete_team,
    get_saml_config, get_subscription, list_invitations, list_members, list_teams, remove_member,
    resend_invitation, set_saml_config, update_role, workspace_access,
};
use crate::daemon::handlers::consumer::ensure_provisioned_handler;
use crate::daemon::handlers::cortex::{
    get_cortex_metrics_handler, get_cortex_skills_handler, list_cortex_patterns_handler,
};
use crate::daemon::handlers::credentials::{
    credentials_api_keys_router, credentials_apps_router, credentials_by_id_router,
    credentials_calendars_router, credentials_mailboxes_router, credentials_oauth_providers_router,
    get_secret_handler, list_credentials_handler, oauth_callback_handler, oauth_initiate_handler,
    secrets_by_path_router, secrets_list_router, CredentialsApiKeysState, CredentialsAppsState,
    CredentialsByIdState, CredentialsCalendarsState, CredentialsMailboxesState,
    CredentialsOAuthProvidersState, SecretsByPathState, SecretsListState,
};
use crate::daemon::handlers::daemon_release::daemon_release_router;
use crate::daemon::handlers::dispatch::dispatch_gateway_handler;
use crate::daemon::handlers::executions::{
    cancel_execution_handler, get_execution_file_handler, get_execution_handler,
    list_executions_handler, stream_events_handler,
};
use crate::daemon::handlers::git_repo::{
    git_repos_router, git_webhook_router, GitReposState, GitWebhookReceiver, GitWebhookState,
};
use crate::daemon::handlers::health::{health_handler, readiness_handler};
use crate::daemon::handlers::identity::{
    identity_router, token_exchange_router, ExchangeState, IdentityState,
};
use crate::daemon::handlers::llm::{llm_aliases_router, with_api_key_lookup, LlmAliasesState};
use crate::daemon::handlers::machine_read::{machine_read_router, MachineReadState};
use crate::daemon::handlers::observability::{
    dashboard_summary_handler, get_stimulus_handler, list_security_incidents_handler,
    list_stimuli_handler, list_storage_violations_handler,
};
use crate::daemon::handlers::operator_escalations::{
    operator_escalations_router, OperatorEscalationsState,
};
use crate::daemon::handlers::profiles::{profiles_router, ProfilesState};
use crate::daemon::handlers::run_archive::{run_archive_router, RunArchiveState};
use crate::daemon::handlers::schedules::{schedules_router, SchedulesState};
use crate::daemon::handlers::script::{scripts_router, ScriptsState};
use crate::daemon::handlers::seal::{
    attest_seal_handler, context_tools_seal_handler, invoke_seal_handler, list_seal_tools_handler,
};
use crate::daemon::handlers::stimulus::{ingest_stimulus_handler, webhook_handler};
use crate::daemon::handlers::swarms::{get_swarm_handler, list_swarms_handler};
use crate::daemon::handlers::tool_approvals::{
    tool_approvals_router, RunningCalls, ToolApprovalsState,
};
use crate::daemon::handlers::vault_client_secrets::{
    vault_client_secrets_router, VaultClientSecretsState,
};
use crate::daemon::handlers::volumes::{volumes_router, VolumesState};
use crate::daemon::handlers::workflow_executions::{
    cancel_workflow_execution_handler, download_run_artifact_handler,
    get_workflow_execution_handler, get_workflow_logs_handler, list_run_artifacts_handler,
    list_workflow_executions_handler, run_steps_router, signal_workflow_execution_handler,
    stream_workflow_logs_handler, RunStepsState,
};
use crate::daemon::handlers::workflow_gates::{workflow_gates_router, WorkflowGatesState};
use crate::daemon::handlers::workflows::{
    get_workflow_handler, list_workflow_versions_handler, list_workflows_handler,
    register_temporal_workflow_handler, set_workflow_status_handler, update_workflow_scope_handler,
    workflow_run_router, WorkflowRunState,
};
use crate::daemon::state::AppState;
use aegis_orchestrator_core::domain::vault_audit::VaultAuditSink;

/// Assemble the full HTTP router with all routes. `vault_audit` receives the
/// vault's audit rows (AEGIS ADR-150 V7).
pub(crate) fn create_router(
    app_state: Arc<AppState>,
    iam_service: Option<Arc<dyn IdentityProvider>>,
    vault_audit: Arc<dyn VaultAuditSink>,
) -> Router {
    let router = Router::new()
        .route("/health", get(health_handler))
        .route("/health/live", get(health_handler))
        .route("/health/ready", get(readiness_handler))
        .route(
            "/v1/seal/jwks",
            get(crate::daemon::handlers::seal::seal_jwks_handler),
        )
        .route("/v1/agents/{agent_id}/execute", post(execute_agent_handler))
        .route("/v1/executions/{execution_id}", get(get_execution_handler))
        .route(
            "/v1/executions/{execution_id}/cancel",
            post(cancel_execution_handler),
        )
        .route(
            "/v1/executions/{execution_id}/events",
            get(stream_events_handler),
        )
        .route(
            "/v1/executions/{execution_id}/files/{*path}",
            get(get_execution_file_handler),
        )
        .route(
            "/v1/agents/{agent_id}/events",
            get(stream_agent_events_handler),
        )
        .route("/v1/executions", get(list_executions_handler))
        .route(
            "/v1/agents",
            post(deploy_agent_handler).get(list_agents_handler),
        )
        .route("/v1/agents/{id}/versions", get(list_agent_versions_handler))
        .route(
            "/v1/agents/{id}",
            get(get_agent_handler).patch(update_agent_handler),
        )
        .route("/v1/agents/{id}/scope", post(update_agent_scope_handler))
        // AEGIS ADR-148: archive or unarchive a tenant's agent version.
        .route("/v1/agents/{id}/status", post(set_agent_status_handler))
        .route("/v1/agents/lookup/{name}", get(lookup_agent_handler))
        .route("/v1/dispatch-gateway", post(dispatch_gateway_handler))
        .route(
            "/v1/workflows",
            post(register_temporal_workflow_handler).get(list_workflows_handler),
        )
        .route(
            "/v1/workflows/{name}/versions",
            get(list_workflow_versions_handler),
        )
        .route("/v1/workflows/{name}", get(get_workflow_handler))
        .route(
            "/v1/workflows/{name}/scope",
            post(update_workflow_scope_handler),
        )
        // AEGIS ADR-148: archive or unarchive a tenant's workflow version.
        .route(
            "/v1/workflows/{name}/status",
            post(set_workflow_status_handler),
        )
        // Note: `/v1/workflows/temporal/register` is an explicit alias of POST `/v1/workflows`
        // for Temporal workflow registration and is kept for compatibility/clarity.
        .route(
            "/v1/workflows/temporal/register",
            post(register_temporal_workflow_handler),
        )
        .route(
            "/v1/workflows/executions",
            get(list_workflow_executions_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}",
            get(get_workflow_execution_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/logs",
            get(get_workflow_logs_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/logs/stream",
            get(stream_workflow_logs_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/artifacts",
            get(list_run_artifacts_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/artifacts/{name}",
            get(download_run_artifact_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/signal",
            post(signal_workflow_execution_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/cancel",
            post(cancel_workflow_execution_handler),
        )
        .route("/v1/seal/attest", post(attest_seal_handler))
        .route("/v1/seal/invoke", post(invoke_seal_handler))
        .route("/v1/seal/tools", get(list_seal_tools_handler))
        .route("/v1/seal/context-tools", post(context_tools_seal_handler))
        .route("/v1/cluster/status", get(cluster_status_handler))
        .route("/v1/cluster/nodes", get(cluster_nodes_handler))
        .route("/v1/cluster/overview", get(cluster_overview_handler))
        .route("/v1/cluster/metrics", get(cluster_metrics_handler))
        .route("/v1/swarms", get(list_swarms_handler))
        .route("/v1/swarms/{swarm_id}", get(get_swarm_handler))
        .route(
            "/v1/stimuli",
            get(list_stimuli_handler).post(ingest_stimulus_handler),
        )
        .route("/v1/stimuli/{stimulus_id}", get(get_stimulus_handler))
        .route(
            "/v1/webhook-sources",
            get(crate::daemon::handlers::webhook_sources::list_webhook_sources_handler)
                .post(crate::daemon::handlers::webhook_sources::register_webhook_source_handler),
        )
        .route(
            "/v1/webhook-sources/{name}",
            get(crate::daemon::handlers::webhook_sources::get_webhook_source_handler)
                .delete(crate::daemon::handlers::webhook_sources::delete_webhook_source_handler),
        )
        .route(
            "/v1/webhook-sources/{name}/rotate-secret",
            post(crate::daemon::handlers::webhook_sources::rotate_webhook_source_secret_handler),
        )
        .route(
            "/v1/webhook-sources/{name}/old-secrets",
            delete(
                crate::daemon::handlers::webhook_sources::end_old_webhook_source_secrets_handler,
            ),
        )
        .route(
            "/v1/security/incidents",
            get(list_security_incidents_handler),
        )
        .route(
            "/v1/storage/violations",
            get(list_storage_violations_handler),
        )
        .route("/v1/dashboard/summary", get(dashboard_summary_handler))
        .route("/v1/cortex/patterns", get(list_cortex_patterns_handler))
        .route("/v1/cortex/skills", get(get_cortex_skills_handler))
        .route("/v1/cortex/metrics", get(get_cortex_metrics_handler))
        .route(
            "/v1/user/rate-limits/usage",
            get(get_user_rate_limit_usage_handler)
                .post(crate::daemon::handlers::admin::record_user_rate_limit_usage_handler),
        )
        // API key management (ADR-093)
        .route(
            "/v1/api-keys",
            get(list_api_keys_handler).post(create_api_key_handler),
        )
        // Validate route MUST come before /{id} to avoid matching "validate" as a UUID
        .route("/v1/api-keys/validate", post(validate_api_key_handler))
        // Zaru ADR-0071 D3, D6: PATCH sets or clears the key's profile.
        .route(
            "/v1/api-keys/{id}",
            delete(revoke_api_key_handler).patch(update_api_key_handler),
        )
        // MCP clients connected by OAuth (Zaru ADR-0088 O6, O7). The
        // resolve route comes before /{id}.
        .route(
            "/v1/mcp-connections",
            get(crate::daemon::handlers::mcp_connections::list_mcp_connections_handler),
        )
        .route(
            "/v1/mcp-connections/resolve",
            post(crate::daemon::handlers::mcp_connections::resolve_mcp_connection_handler),
        )
        .route(
            "/v1/mcp-connections/cli-sessions",
            post(crate::daemon::handlers::mcp_connections::record_cli_session_handler),
        )
        .route(
            "/v1/mcp-connections/{id}",
            delete(crate::daemon::handlers::mcp_connections::revoke_mcp_connection_handler)
                .patch(crate::daemon::handlers::mcp_connections::update_mcp_connection_handler),
        )
        // Keycloak webhook for tenant provisioning (ADR-097)
        // BC-8 Webhook stimulus ingestion (ADR-021).
        // Audit 002 §4.21: cap pre-auth body reads at
        // MAX_WEBHOOK_BODY_BYTES to prevent memory DoS.
        .route(
            "/v1/webhooks/{source}",
            post(webhook_handler).layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        // BC-11 Credential management (ADR-078) — static paths BEFORE parameterized
        .route("/v1/credentials", get(list_credentials_handler))
        .route(
            "/v1/credentials/oauth/initiate",
            post(oauth_initiate_handler),
        )
        .route(
            "/v1/credentials/oauth/callback",
            get(oauth_callback_handler),
        )
        // BC-11 Secrets admin (ADR-034)
        .route("/v1/secrets/{path}", get(get_secret_handler))
        // Colony management (BC-12 / ADR-111): team CRUD, membership, invitations
        .route("/v1/colony/access", get(workspace_access))
        .route("/v1/colony/teams", get(list_teams).post(create_team))
        .route("/v1/colony/teams/{team_id}", delete(delete_team))
        .route("/v1/colony/members", get(list_members))
        .route("/v1/colony/members/{user_id}", delete(remove_member))
        .route("/v1/colony/roles", put(update_role))
        .route(
            "/v1/colony/invitations",
            get(list_invitations).post(create_invitation),
        )
        .route(
            "/v1/colony/invitations/{invitation_id}",
            delete(cancel_invitation),
        )
        .route(
            "/v1/colony/invitations/{invitation_id}/resend",
            post(resend_invitation),
        )
        .route(
            "/v1/colony/invitations/{token}/accept",
            post(accept_invitation),
        )
        .route("/v1/colony/saml", get(get_saml_config).put(set_saml_config))
        .route("/v1/colony/subscription", get(get_subscription))
        // Stripe billing integration (BC-12)
        .merge(
            Router::new()
                .route("/v1/billing/prices", get(list_prices_handler))
                .route("/v1/billing/checkout", post(create_checkout_handler))
                .route("/v1/billing/portal", post(create_portal_handler))
                .route("/v1/billing/seats", post(update_seats_handler))
                .route(
                    "/v1/billing/preview-tier-change",
                    post(preview_tier_change_handler),
                )
                .route("/v1/billing/change-tier", post(change_tier_handler))
                .route("/v1/billing/subscription", get(get_subscription_handler))
                .route("/v1/billing/invoices", get(list_invoices_handler))
                .route_layer(middleware::from_fn(within_time_limit)),
        )
        // Consumer self-service (ADR-097) — login-time tenant provisioning self-heal
        .route(
            "/v1/consumer/ensure-provisioned",
            post(ensure_provisioned_handler),
        )
        .with_state(app_state.clone());

    // AEGIS ADR-169 D2: an operator narrows an any_public_host grant by
    // deleting its row; the deletion names the operator.
    let router = router.merge(
        crate::daemon::handlers::network_grants::admin_network_grants_router(
            crate::daemon::handlers::network_grants::AdminNetworkGrantsState {
                store: app_state.network_grants_store.clone(),
            },
        ),
    );

    // User volumes and their files (Gap 079), and BC-7 Vibe-Code Canvas
    // sessions (ADR-106, Wave C2).
    let router = router.merge(volumes_router(VolumesState {
        user_volume_service: app_state.user_volume_service.clone(),
        file_operations_service: app_state.file_operations_service.clone(),
    }));
    let router = router.merge(canvas_router(CanvasState {
        service: app_state.canvas_service.clone(),
        event_bus: app_state.event_bus.clone(),
    }));

    // BC-7 Script persistence (ADR-110 §D7): saved TypeScript programs for
    // Live Mode / Code Mode client-side execution.
    let router = router.merge(scripts_router(ScriptsState {
        service: app_state.script_service.clone(),
    }));

    // AEGIS ADR-111, Update `plan-by-hand-2026-12-23`: an operator gives a
    // team its plan by hand.
    let router = router.merge(crate::daemon::handlers::team_plans::routes(&app_state));

    // The audit log, for operators to read (AEGIS ADR-073, clauses 10, 13).
    let router = router.merge(crate::daemon::handlers::audit_log::admin_audit_log_router(
        crate::daemon::handlers::audit_log::AdminAuditLogState {
            log: app_state.audit_log.clone(),
        },
    ));

    // The configuration layers, for operators to read and edit (AEGIS
    // ADR-073, clauses 7 and 13), over their own narrow state.
    let router = router.merge(crate::daemon::handlers::config_layers::admin_config_router(
        crate::daemon::handlers::config_layers::AdminConfigState {
            layers: app_state.db_pool.clone().map(|pool| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::PgConfigLayerRepository::new(
                        Arc::new(pool),
                    ),
                )
                    as Arc<dyn crate::daemon::handlers::config_layers::ConfigLayerStore>
            }),
        },
    ));

    // The node registry, for operators to read (AEGIS ADR-073, clause 13),
    // over its own narrow state.
    let router = router.merge(crate::daemon::handlers::admin_nodes::admin_nodes_router(
        crate::daemon::handlers::admin_nodes::AdminNodesState {
            admission: app_state.db_pool.clone().map(|pool| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::PgNodeAdmissionRepository::new(
                        pool,
                    ),
                )
                    as Arc<
                        dyn aegis_orchestrator_core::domain::cluster_membership::NodeAdmissionRepository,
                    >
            }),
            registry: app_state.db_pool.clone().map(|pool| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::PgNodeRegistryRepository::new(
                        pool,
                    ),
                )
                    as Arc<dyn aegis_orchestrator_core::domain::cluster::NodeRegistryRepository>
            }),
            runs: app_state
                .cluster_overview
                .clone()
                .map(|runs| runs as Arc<dyn crate::daemon::handlers::admin_nodes::NodeRuns>),
            versions: app_state.db_pool.clone().map(|pool| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::PgNodeConfigVersions::new(
                        pool,
                    ),
                )
                    as Arc<
                        dyn aegis_orchestrator_core::domain::node_config_versions::NodeConfigVersions,
                    >
            }),
        },
    ));

    // A node's drain, for operators to order, see and end (AEGIS ADR-152,
    // clause 21), over its own narrow state.
    let router = router.merge(crate::daemon::handlers::node_drain::node_drain_router(
        crate::daemon::handlers::node_drain::NodeDrainState {
            drains: app_state.db_pool.clone().map(|pool| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::PgNodeDrainRepository::new(
                        pool,
                    ),
                )
                    as Arc<
                        dyn aegis_orchestrator_core::domain::cluster_membership::NodeDrainRepository,
                    >
            }),
        },
    ));

    // The configuration file a node started with, for operators to read
    // (AEGIS ADR-073, clause 7).
    let router = router.merge(crate::daemon::handlers::admin_node_file::routes(&app_state));

    // The security contexts, for operators to read (AEGIS ADR-073, clause
    // 13), from the store this node evaluates calls against.
    let router = router.merge(
        crate::daemon::handlers::admin_security_contexts::admin_security_contexts_router(
            crate::daemon::handlers::admin_security_contexts::AdminSecurityContextsState {
                contexts: app_state.security_contexts.clone(),
            },
        ),
    );

    // The tenants, for operators to read (AEGIS ADR-073 §6, clause 13),
    // over their own narrow state.
    let router = router.merge(crate::daemon::handlers::admin_tenants::routes(&app_state));

    // A person closes their own account, and keeps it after all, over the
    // narrow `AccountTenants` port. Off with `spec.tenant_erasure`.
    let router = router.merge(
        crate::daemon::handlers::account_closing::account_closing_router(
            crate::daemon::handlers::account_closing::AccountClosingState {
                enabled: app_state.config.spec.tenant_erasure.enabled,
                tenants: app_state
                    .db_pool
                    .clone()
                    .zip(app_state.tenant_repo.clone())
                    .map(|(pool, tenants)| {
                        Arc::new(
                            aegis_orchestrator_core::infrastructure::account_closing::PgAccountTenants::new(
                                pool, tenants,
                            ),
                        )
                            as Arc<dyn aegis_orchestrator_core::infrastructure::account_closing::AccountTenants>
                    }),
                teams: app_state.team_repo.clone(),
                memberships: app_state.membership_repo.clone(),
                work: Arc::new(
                    crate::daemon::handlers::admin_tenant_work::DaemonTenantWork {
                        state: (*app_state).clone(),
                    },
                ),
            },
        ),
    );

    // Admin rate-limit override management (ADR-072, ADR-073 §9). Mounted as
    // its own sub-router over the narrow `RateLimitOverrideStore` port so the
    // operator-only gate in `handlers::admin` is exercised through the real
    // middleware stack by its regression tests.
    let router = router.merge(admin_rate_limit_router(AdminRateLimitState {
        store: app_state
            .rate_limit_override_repo
            .clone()
            .map(|repo| repo as Arc<dyn RateLimitOverrideStore>),
    }));

    // What customers pay, as core keeps it beside what Stripe says, for
    // operators (aegis-architecture ITEM-379).
    let router = router.merge(crate::daemon::handlers::billing::customer_payments::routes(
        &app_state,
    ));

    // BC-7 git repository bindings (ADR-081 Waves A2 / A3) and the Canvas's
    // commit, push and diff (ADR-106 Wave B2), over their own narrow state so
    // their tests drive every route through the real middleware stack.
    let router = router.merge(git_repos_router(GitReposState {
        service: app_state.git_repo_service.clone(),
    }));

    // AEGIS ADR-111, Update `a-plan-ends-2026-12-23`: which teams close, and
    // when, for operators.
    let router = router.merge(crate::daemon::handlers::team_plan_ends::routes(&app_state));

    // AEGIS ADR-111, Update `ownership-transfer-2026-12-31`: a team is handed
    // to another member.
    let router = router.merge(crate::daemon::handlers::team_ownership::routes(&app_state));

    // BC-7 Git webhook (ADR-081 Wave A3) — HMAC-authenticated, exempt from
    // Keycloak JWT via EXEMPT_PATH_PREFIXES ("/v1/webhooks"). Mounted as its
    // own sub-router over the narrow `GitWebhookReceiver` port so its
    // regression tests drive the route over HTTP (aegis-architecture
    // ITEM-98). Audit 002 §4.13: the secret is supplied via the
    // `X-Aegis-Webhook-Secret` header, never in the URL path. Audit 002
    // §4.21: the body is capped at MAX_WEBHOOK_BODY_BYTES.
    let router = router.merge(git_webhook_router(GitWebhookState {
        receiver: app_state
            .git_repo_service
            .clone()
            .map(|service| service as Arc<dyn GitWebhookReceiver>),
    }));

    // Workflow runs (AEGIS ADR-072 §9): `POST /v1/workflows/temporal/execute`
    // and the legacy `POST /v1/workflows/{name}/run`, mounted as their own
    // sub-router over the one use case a run needs, so the 429 of an
    // exhausted window is exercised at the route by their regression tests
    // (aegis-architecture ITEM-83).
    let router = router.merge(workflow_run_router(WorkflowRunState {
        start_workflow_execution: app_state.start_workflow_execution_use_case.clone(),
    }));

    // A run's steps and one step's output (zaru ITEM-2054), over their own
    // narrow state: the reader of both.
    let router = router.merge(run_steps_router(RunStepsState {
        reader: app_state.run_steps.clone(),
    }));

    // A team's repositories whose person is no longer a member, for its
    // owner and admins (AEGIS ADR-136, second Update of 2026-12-30), over
    // their own narrow state.
    let router = router.merge(
        crate::daemon::handlers::git_left_behind::git_left_behind_router(
            crate::daemon::handlers::git_left_behind::GitLeftBehindState {
                repositories: app_state.git_repo_service.clone().map(|service| {
                    service
                        as Arc<dyn crate::daemon::handlers::git_left_behind::LeftBehindRepositories>
                }),
            },
        ),
    );

    // Tool approvals (AEGIS ADR-126 D4): a user answers a gated tool call
    // and manages "always allow". Over their own narrow state: the gate's
    // service and the tool invocation service, which runs an approved call.
    let web_client_id = app_state.config.spec.zaru.as_ref().map_or_else(
        || aegis_orchestrator_core::domain::node_config::DEFAULT_WEB_CLIENT_ID.to_string(),
        |zaru| zaru.web_client_id.clone(),
    );
    let router = router.merge(tool_approvals_router(ToolApprovalsState {
        service: app_state.tool_invocation_service.tool_approvals(),
        runner: app_state.tool_invocation_service.clone(),
        running: RunningCalls::of_this_process(),
        provider_states: app_state.tool_invocation_service.provider_states(),
        web_client_id: web_client_id.clone(),
    }));

    // The Human gates a person's running workflow executions wait on, over
    // their own narrow state: the executions with their event trails, and
    // the workflows for each gate's name.
    let router = router.merge(workflow_gates_router(WorkflowGatesState {
        executions: app_state.workflow_execution_repo.clone(),
        workflows: app_state.workflow_repo.clone(),
        approvals: app_state.tool_invocation_service.tool_approvals(),
    }));

    // Schedules (AEGIS ADR-139 N10) and the worker's fire route (N6), over
    // their own narrow state: the schedule service, and the agents and
    // workflows a defaults read looks its target up in (N12).
    let router = router.merge(schedules_router(SchedulesState {
        service: app_state.schedule_service.clone(),
        agents: app_state.agent_service.clone(),
        workflows: app_state.workflow_repo.clone(),
    }));

    // The archive of runs that ended, over its own narrow state.
    let router = router.merge(run_archive_router(RunArchiveState {
        service: app_state.run_archive.clone(),
    }));

    // Profiles (AEGIS ADR-140 D3): a person's named sets of their own
    // bindings with an allow-list that only narrows, over their own narrow
    // state.
    let router = router.merge(profiles_router(ProfilesState {
        service: app_state.profile_service.clone(),
    }));

    // An operator decommissions and recommissions a node (AEGIS ADR-061).
    let router = router.merge(crate::daemon::handlers::cluster::node_registry_router(
        crate::daemon::handlers::cluster::NodeRegistryState {
            registry: app_state.db_pool.clone().map(|pool| {
                Arc::new(
                    aegis_orchestrator_core::infrastructure::cluster::PgNodeRegistryRepository::new(
                        pool,
                    ),
                )
                    as Arc<dyn aegis_orchestrator_core::domain::cluster::NodeRegistryRepository>
            }),
        },
    ));
    // Workload identities (AEGIS ADR-164 W2): a workspace's members list
    // its trusted issuers and their bindings. Read only: every change is an
    // approval-gated `aegis.identity.*` tool.
    let router = router.merge(identity_router(IdentityState {
        service: app_state.tool_invocation_service.workload_identity(),
    }));
    // The token exchange (AEGIS ADR-164 W3): exempt from the Keycloak
    // middleware, authenticated by the subject token it is given.
    let router = router.merge(token_exchange_router(ExchangeState {
        service: app_state.token_exchange.clone(),
        trusted_proxies: app_state.trusted_proxies.clone(),
    }));
    // The machine read (AEGIS ADR-164 W7): exempt from the Keycloak
    // middleware, authenticated by the machine token the exchange issued.
    let router = router.merge(machine_read_router(MachineReadState {
        service: app_state.machine_read.clone(),
    }));

    // Credential bindings by id (ADR-078; security audit 003 F-1), over
    // their own narrow state so the service-side reach rule is driven
    // through the real middleware stack by the handler tests.
    let router = router.merge(credentials_by_id_router(CredentialsByIdState {
        credential_service: app_state.credential_service.clone(),
        audit: vault_audit.clone(),
    }));

    // Storing an API key, over its own narrow state so the store's audit row
    // (AEGIS ADR-150 V7) has its sink; the answer is unchanged.
    let router = router.merge(credentials_api_keys_router(CredentialsApiKeysState {
        credential_service: app_state.credential_service.clone(),
        audit: vault_audit.clone(),
    }));

    // Writing and deleting a platform secret path, over their own narrow
    // state beside `GET /v1/secrets/{path}`, for their audit rows (V7).
    let router = router.merge(secrets_by_path_router(SecretsByPathState {
        secrets_manager: app_state.secrets_manager.clone(),
        audit: vault_audit.clone(),
    }));

    // A team workspace's read-only database query: the connection URL is a
    // workspace secret read inside the orchestrator and never answered, and
    // each query writes a vault audit row.
    let router = router.merge(crate::daemon::handlers::db_query::db_query_router(
        crate::daemon::handlers::db_query::DbQueryState {
            secrets_manager: app_state.secrets_manager.clone(),
            audit: vault_audit.clone(),
            teams: app_state.team_repo.clone(),
            memberships: app_state.membership_repo.clone(),
        },
    ));

    // A workspace's own secrets, which a workflow's container step names as
    // ((secret.PATH#FIELD)): in a team only the owner or an admin writes by
    // this route, and each write writes a vault audit row.
    let router = router.merge(
        crate::daemon::handlers::workspace_secrets::workspace_secrets_router(
            crate::daemon::handlers::workspace_secrets::WorkspaceSecretsState {
                secrets_manager: app_state.secrets_manager.clone(),
                audit: vault_audit.clone(),
                teams: app_state.team_repo.clone(),
                memberships: app_state.membership_repo.clone(),
            },
        ),
    );

    // Listing the platform's secret paths (AEGIS ADR-150 V8), over its own
    // narrow state beside `GET /v1/secrets/{path}`.
    let router = router.merge(secrets_list_router(SecretsListState {
        secrets_manager: app_state.secrets_manager.clone(),
    }));

    // Client secrets (AEGIS ADR-150 V10): a declared confidential client
    // keeps the tokens of its own sessions in the vault.
    let router = router.merge(vault_client_secrets_router(VaultClientSecretsState {
        secrets_manager: app_state.secrets_manager.clone(),
        vault: app_state.config.spec.vault.clone(),
        audit: vault_audit.clone(),
    }));

    // Mailbox connections by SMTP and IMAP (AEGIS ADR-125 D1), over their
    // own narrow state and beneath the same authentication layers as
    // `/v1/credentials/api-keys`.
    let router = router.merge(credentials_mailboxes_router(CredentialsMailboxesState {
        credential_service: app_state.credential_service.clone(),
        audit: vault_audit.clone(),
    }));

    // Calendar accounts by CalDAV password (AEGIS ADR-138 K10), over their
    // own narrow state and beneath the same authentication layers as
    // `/v1/credentials/mailboxes`.
    let router = router.merge(credentials_calendars_router(CredentialsCalendarsState {
        credential_service: app_state.credential_service.clone(),
        audit: vault_audit.clone(),
    }));

    // A person's connection that holds an App's key (AEGIS ADR-157, Update of
    // 2026-12-30, R12): stored and replaced signed in on the web alone.
    let router = router.merge(credentials_apps_router(CredentialsAppsState {
        credential_service: app_state.credential_service.clone(),
        audit: vault_audit,
        web_client_id,
    }));

    // The OAuth providers the registry serves, by name and display name
    // (AEGIS ADR-125, Update of 2026-10-04, clause 2), beneath the same
    // authentication layers as `GET /v1/credentials`.
    let router = router.merge(credentials_oauth_providers_router(
        CredentialsOAuthProvidersState {
            credential_service: app_state.credential_service.clone(),
        },
    ));

    // Model alias lookup (AEGIS ADR-124 D3): the model an alias resolves to,
    // read from the daemon's one provider registry, the instance the inner
    // loop routes every model call through (`AppState::llm_registry`).
    // Exempt from the JWT-only IAM layer, which still attaches a valid JWT's
    // identity on this path; the handler also accepts an `aegis_*` API key
    // by the lookup `/v1/seal/attest` uses (Zaru ADR-0049 D4) and refuses
    // everything else with 401.
    let router = router.merge(with_api_key_lookup(
        llm_aliases_router(LlmAliasesState {
            registry: app_state.llm_registry.clone(),
        }),
        lookup_from_repo(
            app_state.api_key_repo.as_ref(),
            app_state.operator_escalations.as_ref(),
            app_state.person_tiers.as_ref(),
        ),
    ));

    // Operator escalation (AEGIS ADR-129): the operator web interface mints
    // a code, an API key redeems it, and either ends it. Exempt from the
    // JWT-only IAM layer, which still attaches a valid JWT's identity and
    // claims on the web interface's routes; the handlers admit exactly D13's
    // token there and an `aegis_*` key on the redemption routes.
    let router = router.merge(operator_escalations_router(OperatorEscalationsState {
        service: app_state.operator_escalations.clone(),
        api_keys: lookup_from_repo(
            app_state.api_key_repo.as_ref(),
            app_state.operator_escalations.as_ref(),
            app_state.person_tiers.as_ref(),
        ),
    }));

    // ADR-157 D10 (Update of 2026-12-10): this node's own executable, served
    // as an edge daemon release. Unauthenticated (exempt in both layers
    // below): a hub fetches it with a plain GET and checks its SHA-256.
    let router = router.merge(daemon_release_router(app_state.daemon_release.clone()));

    // ADR-117 §F: mount `/v1/edge/*` whenever the edge bundle was constructed
    // (i.e. a Postgres pool is available). Pure-worker deployments without a
    // pool skip this mount and never serve the operator surface.
    let router = if let Some(edge_state) = app_state.edge_api.clone() {
        router.merge(aegis_orchestrator_core::api::rest::edge::router(edge_state))
    } else {
        router
    };

    // Tenant-context middleware (ADR-056, ADR-111 §Tenant-Context Header
    // Extension) — inserts the resolved TenantId into request extensions and
    // enforces consumer team-switch authorization via MembershipRepository.
    let tenant_state = app_state.tenant_middleware_state();
    let router = apply_request_auth_layers(
        router,
        tenant_state,
        iam_service,
        app_state.request_tiers.clone(),
        app_state.mcp_connections.clone(),
    );

    // Outside the authentication stack: some routes read a body before they
    // know its sender, and a refused body is answered here, whatever its
    // handler made of it.
    let router = router.layer(middleware::from_fn_with_state(
        app_state.body_places.clone(),
        crate::daemon::body_places::hold_large_bodies,
    ));

    // The text of a 500 is one sentence with a request id. Around every route
    // and the authentication stack, so that a new route is covered as well.
    let router = router.layer(middleware::from_fn(
        crate::daemon::fault_answer::no_inner_words,
    ));

    // AEGIS ADR-058: count and time every request under its route template.
    // Applied last, so it is outermost on every route and on the fallback:
    // requests the authentication stack refuses, and requests no route
    // matched, are counted too.
    router.layer(middleware::from_fn(
        aegis_orchestrator_core::presentation::metrics_middleware::metrics_middleware,
    ))
}

/// Wrap `router` in the request authentication stack every daemon route
/// sits behind: `tenant_context_middleware` inside, then
/// [`hold_identity_to_person_tier`], `iam_auth_middleware` outside (axum
/// applies the last `.layer()` outermost, so the IAM layer runs first and
/// inserts the `UserIdentity` the next two read).
///
/// When `iam_service` is `None` — a node whose config has no `spec.iam`
/// block, which `server.rs` refuses for production-labelled nodes — no
/// authentication layer is mounted and handlers see no `UserIdentity`.
/// Handlers gating on identity must therefore treat a missing identity as
/// a refusal.
pub(crate) fn apply_request_auth_layers(
    router: Router,
    tenant_state: aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState,
    iam_service: Option<Arc<dyn IdentityProvider>>,
    person_tiers: Option<Arc<dyn PersonTiers>>,
    cli_sessions: Option<Arc<dyn crate::daemon::handlers::mcp_connections::McpConnectionStore>>,
) -> Router {
    use aegis_orchestrator_core::infrastructure::server_timing;
    // Each `mark_*` sits just inside the layer it times, closing that
    // layer's stage when the request reaches it; `server_timing_layer` is
    // outermost and writes the header for a handler that publishes one.
    let router = router.layer(middleware::from_fn(server_timing::mark_tenant));
    let router = router.layer(middleware::from_fn_with_state(
        tenant_state,
        aegis_orchestrator_core::presentation::tenant_middleware::tenant_context_middleware,
    ));
    let router = router.layer(middleware::from_fn(server_timing::mark_tier));
    let router = router.layer(middleware::from_fn_with_state(
        person_tiers,
        hold_identity_to_person_tier,
    ));
    let router = router.layer(middleware::from_fn(server_timing::mark_auth));
    // Inside the IAM layer, so it reads the token's claims that layer
    // attaches: an aegis-cli sign-in revoked in Zaru is refused from the
    // next call on (security-audits/018).
    let router = router.layer(middleware::from_fn_with_state(
        cli_sessions,
        refuse_revoked_cli_session,
    ));

    let router = if let Some(iam_service) = iam_service {
        router.layer(middleware::from_fn_with_state(
            iam_service,
            aegis_orchestrator_core::presentation::keycloak_auth::iam_auth_middleware,
        ))
    } else {
        router
    };
    router.layer(middleware::from_fn(server_timing::server_timing_layer))
}

/// Refuse a request whose token is an `aegis-cli` sign-in revoked in Zaru,
/// `401` `cli_session_revoked`; a revocation that cannot be read refuses
/// it `503` rather than let it through. Any other request passes.
async fn refuse_revoked_cli_session(
    axum::extract::State(store): axum::extract::State<
        Option<Arc<dyn crate::daemon::handlers::mcp_connections::McpConnectionStore>>,
    >,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    use crate::daemon::handlers::mcp_connections::{cli_session_revoked, CLI_SESSION_REVOKED};
    use axum::response::IntoResponse;
    let claims = request
        .extensions()
        .get::<aegis_orchestrator_core::presentation::keycloak_auth::TokenClaims>();
    if let (Some(store), Some(claims)) = (store.as_ref(), claims) {
        match cli_session_revoked(store.as_ref(), &claims.0).await {
            Ok(false) => {}
            Ok(true) => {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    axum::Json(serde_json::json!({
                        "error": "cli_session_revoked",
                        "message": CLI_SESSION_REVOKED,
                    })),
                )
                    .into_response()
            }
            Err(e) => {
                tracing::warn!(error = %e, "a CLI sign-in's revocation could not be read");
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(serde_json::json!({"error": "cli_session_unknown"})),
                )
                    .into_response();
            }
        }
    }
    next.run(request).await
}

/// Hold the request's consumer identity to its person's tier (AEGIS ADR-081,
/// Update of 2026-12-12): every limit a handler reads from the identity is
/// then the person's, whatever the token's `zaru_tier` claim says. A tier
/// that cannot be read refuses the request 503 rather than guess one. On a
/// node with no database (no resolver), the identity is unchanged.
pub(crate) async fn hold_identity_to_person_tier(
    axum::extract::State(person_tiers): axum::extract::State<Option<Arc<dyn PersonTiers>>>,
    mut request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let (Some(tiers), Some(identity)) = (
        person_tiers.as_deref(),
        request
            .extensions_mut()
            .get_mut::<aegis_orchestrator_core::domain::iam::UserIdentity>(),
    ) {
        if let Err(e) =
            aegis_orchestrator_core::application::person_tier::hold_to_person_tier(tiers, identity)
                .await
        {
            tracing::warn!(error = %e, "the caller's tier could not be read");
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "error": "tier_unavailable",
                    "message": "Your plan could not be read. Try again shortly."
                })),
            )
                .into_response();
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    /// AEGIS DEC-170 CLAUSE-975 (zaru ITEM-881): the worker reports a run's
    /// events over `ExecutionEvents` only. The legacy HTTP route is not routed
    /// and its handler is gone.
    #[test]
    fn the_legacy_temporal_events_route_is_gone() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            !src.contains("/v1/temporal-events"),
            "/v1/temporal-events is still routed"
        );
        assert!(
            !src.contains("temporal_events_handler"),
            "temporal_events_handler is still named by the router"
        );
        let dispatch = include_str!("handlers/dispatch.rs");
        assert!(
            !dispatch.contains("fn temporal_events_handler"),
            "handlers/dispatch.rs still defines temporal_events_handler"
        );
        // The `ExecutionEvents` intake holds the listener; no handler reads it.
        assert!(
            !include_str!("state.rs").contains("temporal_event_listener"),
            "AppState still holds the temporal event listener"
        );
    }

    /// Nothing is deleted (AEGIS ADR-148 A2, its Update of 2026-12-16):
    /// an agent or a workflow leaves its tenant by archive, through
    /// `/status`, and no route deletes one.
    #[test]
    fn no_route_deletes_an_agent_or_a_workflow() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        for handler in ["delete_agent_handler", "delete_workflow_handler"] {
            assert!(!src.contains(handler), "{handler} is still routed");
        }
        for path in [
            "\"/v1/agents/{id}/status\"",
            "\"/v1/workflows/{name}/status\"",
        ] {
            assert!(src.contains(path), "{path} is not routed");
        }
    }

    /// aegis-architecture ITEM-153: no route exchanges a device code. The
    /// device poll never started a device authorization: it took the device
    /// code as an authorization-code flow's state and sent the provider the
    /// literal code `device_flow`, so it could complete nothing and only
    /// consume a pending flow's state. The browser flow (initiate, callback)
    /// is what connects an account.
    #[test]
    fn no_route_polls_a_device_flow() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            !src.contains("/v1/credentials/oauth/device/poll"),
            "the device poll is still routed"
        );
        for path in [
            "\"/v1/credentials/oauth/initiate\"",
            "\"/v1/credentials/oauth/callback\"",
        ] {
            assert!(src.contains(path), "{path} is not routed");
        }
        let credentials = include_str!("handlers/credentials.rs");
        let credentials = &credentials[..credentials.find("#[cfg(test)]").unwrap()];
        assert!(
            !credentials.contains("\"device_flow\""),
            "a literal authorization code is still sent to a provider"
        );
    }

    /// POST /v1/stimuli is the stimulus router (ADR-021): it is routed to
    /// the handler that runs it, beside listing and reading stimuli.
    #[test]
    fn stimuli_are_posted_listed_and_read() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let at = src.find("\"/v1/stimuli\"").expect("/v1/stimuli is routed");
        let call = &src[at..at + src[at..].find(".route(").unwrap_or(src.len() - at)];
        assert!(call.contains("get(list_stimuli_handler)"), "{call}");
        assert!(
            call.contains(".post(ingest_stimulus_handler)"),
            "POST /v1/stimuli is not routed to the stimulus router: {call}"
        );
    }

    /// The volume routes and the canvas routes are served by the daemon,
    /// each once: `create_router` merges the router that holds them all and
    /// routes none of them itself (axum refuses a route added twice when the
    /// daemon starts).
    #[test]
    fn the_volume_and_canvas_routes_are_merged_into_the_daemon_router_once() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        for merged in [
            "router.merge(volumes_router(VolumesState {",
            "router.merge(canvas_router(CanvasState {",
        ] {
            assert_eq!(src.matches(merged).count(), 1, "{merged}");
        }
        for path in ["\"/v1/volumes", "\"/v1/canvas"] {
            assert!(!src.contains(path), "{path} is routed beside its router");
        }
    }

    /// The script routes are served by the daemon, once: `create_router`
    /// merges the router that holds them all and routes none of them itself.
    #[test]
    fn the_script_routes_are_merged_into_the_daemon_router_once() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let merged = "router.merge(scripts_router(ScriptsState {";
        assert_eq!(src.matches(merged).count(), 1, "{merged}");
        assert!(
            !src.contains("\"/v1/scripts"),
            "a script route is routed beside its router"
        );
    }

    /// AEGIS ADR-169 D2, Update of 2026-12-19 on where the grants live,
    /// item 5: an operator narrows an any_public_host grant by deleting its
    /// row, and lists them. The grants' routes are mounted on the daemon.
    #[test]
    fn operators_list_and_delete_any_public_host_grants() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("network_grants::admin_network_grants_router("),
            "the any-public-host grants are not routed"
        );
    }

    /// AEGIS ADR-073, clauses 10 and 13: the audit log's read is mounted on
    /// the daemon.
    #[test]
    fn operators_read_the_audit_log() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("audit_log::admin_audit_log_router("),
            "the audit log is not routed"
        );
    }

    /// AEGIS ADR-073, clauses 7 and 13: the configuration layers' routes
    /// are mounted on the daemon.
    #[test]
    fn operators_read_and_write_the_configuration_layers() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("config_layers::admin_config_router("),
            "the configuration layers are not routed"
        );
    }

    /// AEGIS ADR-073, clause 13: the node registry's reads are mounted on
    /// the daemon.
    #[test]
    fn operators_read_the_node_registry() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("admin_nodes::admin_nodes_router("),
            "the node registry is not routed"
        );
    }

    /// AEGIS ADR-152, clause 21: a node's drain is mounted on the daemon.
    #[test]
    fn operators_drain_a_node() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("node_drain::node_drain_router("),
            "a node's drain is not routed"
        );
    }

    /// AEGIS ADR-073, clause 7: the read of a node's configuration file is
    /// mounted on the daemon.
    #[test]
    fn operators_read_a_nodes_configuration_file() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("admin_node_file::routes("),
            "a node's configuration file is not routed"
        );
    }

    /// AEGIS ADR-073, clause 13: the security contexts' reads are mounted on
    /// the daemon.
    #[test]
    fn operators_read_the_security_contexts() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("admin_security_contexts::admin_security_contexts_router("),
            "the security contexts are not routed"
        );
    }

    /// AEGIS ADR-073 §6, clause 13: the tenants' reads are mounted on the
    /// daemon.
    #[test]
    fn operators_read_the_tenants() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("admin_tenants::routes("),
            "the tenants are not routed"
        );
        let routes = include_str!("handlers/admin_tenants.rs");
        for route in [
            "suspend",
            "resume",
            "storage",
            "users",
            "agents",
            "executions",
        ] {
            let path = format!("\"/v1/admin/tenants/{{slug}}/{route}\"");
            assert!(routes.contains(&path), "{path} is not routed");
        }
    }

    /// Nothing is deleted (AEGIS ADR-148 A2): a run that has ended is
    /// archived, and no route deletes its record.
    #[test]
    fn no_route_deletes_a_run() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let mut of_runs = 0;
        for call in src.split(".route(").skip(1) {
            let path = call.trim_start();
            if !path.starts_with("\"/v1/executions")
                && !path.starts_with("\"/v1/workflows/executions")
            {
                continue;
            }
            of_runs += 1;
            assert!(!call.contains("delete("), "a run is deleted by {call}");
        }
        assert!(of_runs > 0, "no route of a run was read");
    }

    /// The repository routes are served by the daemon, once:
    /// `create_router` merges `git_repos_router`, which holds them all, and
    /// routes none of them itself (axum refuses a route added twice when
    /// the daemon starts).
    #[test]
    fn the_repository_routes_are_merged_into_the_daemon_router_once() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert_eq!(
            src.matches("router.merge(git_repos_router(GitReposState {")
                .count(),
            1,
            "the repository routes are not merged into the daemon router once"
        );
        assert!(
            !src.contains("\"/v1/storage/git"),
            "a repository route is routed beside git_repos_router"
        );
    }

    /// AEGIS ADR-111, Update `plan-by-hand-2026-12-23`: the daemon routes the
    /// plans operators give teams.
    #[test]
    fn operators_give_teams_a_plan() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(
            src.contains("team_plans::routes("),
            "the plans given by hand are not routed"
        );
    }

    /// The routes under `/v1/webhooks` are exempt from the bearer check
    /// (`presentation::keycloak_auth`), so each must verify its sender
    /// itself. A route that verified nothing, `/v1/webhooks/keycloak`,
    /// provisioned tenants for anyone who posted to it; nothing sent to it,
    /// and it was removed. Every handler named here verifies a signature:
    /// `webhook_handler` (Stripe's, or a registered source's HMAC) and
    /// `webhook_git_repo` (the binding's HMAC), whose route
    /// `handlers::git_repo::git_webhook_router` holds.
    #[test]
    fn every_webhook_route_verifies_its_sender() {
        const VERIFYING: [&str; 2] = ["webhook_handler", "webhook_git_repo"];
        let router = include_str!("router.rs");
        let git_repo = include_str!("handlers/git_repo.rs");
        let source = [router, git_repo]
            .map(|s| &s[..s.find("#[cfg(test)]").unwrap_or(s.len())])
            .concat();
        assert!(
            source.contains("router.merge(git_webhook_router(GitWebhookState {"),
            "the git webhook route is not merged into the daemon router"
        );
        let mut seen = 0;
        for (at, _) in source.match_indices(".route(") {
            let call = &source[at..];
            if !call[".route(".len()..]
                .trim_start()
                .starts_with("\"/v1/webhooks")
            {
                continue;
            }
            // The `.route(...)` call alone, to its matching parenthesis.
            let open = call.find('(').unwrap();
            let mut depth = 0;
            let mut end = open;
            for (i, ch) in call[open..].char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let call = &call[..end];
            seen += 1;
            assert!(
                VERIFYING.iter().any(|h| call.contains(&format!("({h})"))),
                "a route under the exempt /v1/webhooks prefix names a handler that verifies no sender: {call}"
            );
        }
        assert!(seen >= 2, "the webhook routes were not found");
        assert!(
            !source.contains("/v1/webhooks/keycloak"),
            "/v1/webhooks/keycloak is served by a handler of its own"
        );
    }

    /// Every request the daemon serves is counted and timed
    /// (`aegis_http_requests_total`, `aegis_http_request_duration_seconds`,
    /// AEGIS ADR-058): the metrics layer is the last one `create_router`
    /// applies, so it sits outside the authentication stack and sees the
    /// requests that stack refuses as well as the ones no route matched.
    #[test]
    fn every_daemon_request_is_counted_and_timed() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let start = src.find("pub(crate) fn create_router(").unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        let body = &src[start..end];
        let auth = body
            .rfind("apply_request_auth_layers(")
            .expect("create_router applies the authentication stack");
        let metrics = body.rfind("metrics_middleware").expect(
            "create_router mounts no HTTP metrics layer, so aegis_http_requests_total is never recorded",
        );
        assert!(
            metrics > auth,
            "the HTTP metrics layer sits inside the authentication stack, so a refused request is not counted"
        );
    }

    /// Some routes read a body before they know its sender, so the limit on
    /// bodies sits outside the authentication stack; it sits inside the
    /// metrics, so a refusal is counted as what the sender was told.
    #[test]
    fn every_request_body_is_limited_before_the_sender_is_known() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let start = src.find("pub(crate) fn create_router(").unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        let body = &src[start..end];
        let auth = body.rfind("apply_request_auth_layers(").unwrap();
        let bodies = body
            .rfind("hold_large_bodies")
            .expect("create_router limits no request body");
        let metrics = body.rfind("metrics_middleware").unwrap();
        assert!(auth < bodies && bodies < metrics);
    }

    /// A route added later is answered as the others are: the layer that
    /// replaces the text of a 500 stands after the last route and around the
    /// authentication stack.
    #[test]
    fn no_route_stands_outside_the_layer_that_answers_a_500() {
        let src = include_str!("router.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let start = src.find("pub(crate) fn create_router(").unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        let body = &src[start..end];
        let layer = body
            .rfind("no_inner_words")
            .expect("create_router mounts no layer that answers a 500");
        let auth = body.rfind("apply_request_auth_layers(").unwrap();
        assert!(
            layer > auth,
            "the layer sits inside the authentication stack"
        );
        for added in [".route(", ".merge(", ".nest(", ".fallback"] {
            assert!(
                !body[layer..].contains(added),
                "{added} stands after the layer, so what it adds is not covered"
            );
        }
    }

    /// A person signed in with a token whose `zaru_tier` claim says Free,
    /// who is a Business team's member: every REST handler sees Business
    /// (AEGIS ADR-081, Update of 2026-12-12).
    #[tokio::test]
    async fn a_rest_caller_is_held_to_the_persons_tier_not_the_claim() {
        use std::sync::Arc;

        use aegis_orchestrator_core::application::person_tier::{PersonTierError, PersonTiers};
        use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
        use aegis_orchestrator_core::domain::tenant::TenantId;
        use axum::routing::get;
        use axum::{middleware, Extension, Router};

        const SUB: &str = "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6";
        struct Business;
        #[async_trait::async_trait]
        impl PersonTiers for Business {
            async fn tier_of(&self, _user_id: &str) -> Result<ZaruTier, PersonTierError> {
                Ok(ZaruTier::Business)
            }
        }
        async fn signed_in_free(
            mut request: axum::extract::Request,
            next: middleware::Next,
        ) -> axum::response::Response {
            request.extensions_mut().insert(UserIdentity {
                sub: SUB.to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: TenantId::for_consumer_user(SUB).unwrap(),
                },
            });
            next.run(request).await
        }
        async fn tier(Extension(identity): Extension<UserIdentity>) -> String {
            match identity.identity_kind {
                IdentityKind::ConsumerUser { zaru_tier, .. } => zaru_tier.to_claim_str().into(),
                _ => "none".into(),
            }
        }

        let tiers: Option<Arc<dyn PersonTiers>> = Some(Arc::new(Business));
        let app = Router::new()
            .route("/", get(tier))
            .layer(middleware::from_fn_with_state(
                tiers,
                super::hold_identity_to_person_tier,
            ))
            .layer(middleware::from_fn(signed_in_free));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let seen = reqwest::get(format!("http://{addr}/"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(seen, "business");
    }
}
