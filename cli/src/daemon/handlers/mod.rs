// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! HTTP handler modules for the daemon server.

use aegis_orchestrator_core::domain::{
    iam::{resolve_effective_tenant, IdentityKind, UserIdentity, ZaruTier},
    tenant::TenantId,
};
use axum::{http::StatusCode, Json};

pub(crate) mod account_closing;
pub(crate) mod admin;
pub(crate) mod admin_node_file;
#[cfg(test)]
mod admin_node_file_tests;
pub(crate) mod admin_nodes;
#[cfg(test)]
mod admin_nodes_tests;
pub(crate) mod admin_security_contexts;
#[cfg(test)]
mod admin_security_contexts_tests;
pub(crate) mod admin_tenant_use;
#[cfg(test)]
mod admin_tenant_use_tests;
pub(crate) mod admin_tenant_work;
pub(crate) mod admin_tenants;
#[cfg(test)]
mod admin_tenants_tests;
pub(crate) mod agents;
pub(crate) mod api_keys;
pub(crate) mod approval_notices;
pub(crate) mod audit_log;
#[cfg(test)]
mod audit_log_tests;
pub(crate) mod billing;
pub(crate) mod billing_time_limit;
pub(crate) mod canvas;
pub(crate) mod cluster;
pub(crate) mod colony;
pub(crate) mod config_layers;
#[cfg(test)]
mod config_layers_tests;
pub(crate) mod consumer;
pub(crate) mod cortex;
pub(crate) mod credentials;
pub(crate) mod daemon_release;
pub(crate) mod db_query;
pub(crate) mod dispatch;
pub(crate) mod erased_accounts;
pub(crate) mod executions;
pub(crate) mod git_left_behind;
pub(crate) mod git_repo;
pub(crate) mod health;
pub(crate) mod identity;
pub(crate) mod llm;
pub(crate) mod machine_read;
pub(crate) mod mcp_connections;
pub(crate) mod network_grants;
pub(crate) mod node_drain;
#[cfg(test)]
mod node_drain_tests;
pub(crate) mod observability;
#[cfg(test)]
mod observability_tests;
pub(crate) mod operator_escalations;
pub(crate) mod payment_notice;
pub(crate) mod price_list;
pub(crate) mod profiles;
pub(crate) mod run_archive;
pub(crate) mod schedules;
pub(crate) mod script;
pub(crate) mod seal;
pub(crate) mod stimulus;
#[cfg(test)]
pub(crate) mod stripe_stand_in;
pub(crate) mod swarms;
#[cfg(test)]
mod swarms_tests;
pub(crate) mod team_invitation_mail;
pub(crate) mod team_ownership;
pub(crate) mod team_plan_ends;
pub(crate) mod team_plans;
#[cfg(test)]
pub(crate) mod test_key_workspaces;
#[cfg(test)]
pub(crate) mod test_mcp_connections;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) mod tool_approvals;
pub(crate) mod vault_client_secrets;
pub(crate) mod volumes;
pub(crate) mod webhook_sources;
pub(crate) mod workflow_executions;
pub(crate) mod workflow_gates;
pub(crate) mod workflows;
pub(crate) mod workspace_secrets;
#[cfg(test)]
pub(crate) mod workspace_test_support;

/// Default maximum number of executions that can be returned by a single
/// `list_executions` request when `max_execution_list_limit` is not
/// explicitly configured. This value should remain consistent with the
/// default used in configuration rendering.
pub const DEFAULT_MAX_EXECUTION_LIST_LIMIT: usize = 1000;

/// The response header that names the offset of a list's next page; absent
/// on the last page.
pub(crate) const NEXT_OFFSET_HEADER: &str = "x-next-offset";

/// [`NEXT_OFFSET_HEADER`] of a page whose next one begins at `next_offset`.
pub(crate) fn next_offset_header(next_offset: Option<usize>) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    if let Some(next_offset) = next_offset {
        headers.insert(NEXT_OFFSET_HEADER, next_offset.into());
    }
    headers
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub(crate) struct LimitQuery {
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct CortexQueryParams {
    pub(crate) q: Option<String>,
    pub(crate) limit: Option<usize>,
}

pub(crate) const TENANT_DELEGATION_HEADER: &str = "x-tenant-id";

/// The caller's identity, or the refusal of a call that has none.
///
/// A handler that stores or reads by owner calls this after its scope check.
/// No caller without an identity reaches it today: with `spec.iam` the IAM
/// layer answers 401 first, and without it the empty `ScopeGuard` answers
/// 403 (`router.rs`, `apply_request_auth_layers`). It refuses rather than
/// inventing an owner, as AEGIS ADR-035's Update S3 refuses a call with no
/// authenticated identity.
pub(crate) fn require_identity(
    identity: Option<&UserIdentity>,
) -> Result<&UserIdentity, (StatusCode, Json<serde_json::Value>)> {
    identity.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "authentication_required" })),
        )
    })
}

/// The owner a handler stores and reads by: the caller's own subject.
pub(crate) fn owner_of(identity: &UserIdentity) -> String {
    identity.sub.clone()
}

/// The Zaru tier a handler applies: a consumer's own tier; every other
/// identity kind (operator, service account, tenant user) is not gated by a
/// Zaru tier, so it is `Enterprise`.
pub(crate) fn zaru_tier_of(identity: &UserIdentity) -> ZaruTier {
    aegis_orchestrator_core::application::git_repo_service::zaru_tier_of(Some(identity))
}

/// The tenant a request acts in: the active team workspace when the
/// request named one (`X-Tenant-Id`), which the tenant middleware admits only
/// for a team the caller is an active member of (ADR-111), otherwise the
/// caller's own tenant, exactly as [`tenant_id_from_identity`] gives it.
/// Without it, a person working in a team's workspace in Zaru registered and
/// ran every workflow in their own tenant.
pub(crate) fn tenant_for_request(
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
) -> TenantId {
    match workspace {
        Some(team) if team.is_team() => team.clone(),
        _ => tenant_id_from_identity(identity),
    }
}

pub(crate) fn tenant_id_from_identity(identity: Option<&UserIdentity>) -> TenantId {
    match identity {
        Some(UserIdentity {
            identity_kind: IdentityKind::ConsumerUser { tenant_id, .. },
            sub,
            ..
        }) => {
            // Self-heal: if the JWT's tenant_id claim was absent, the IAM
            // service falls back to the shared "zaru-consumer" slug. For any
            // per-user concern (billing, tier sync, provisioning), derive the
            // real per-user tenant from the sub. ADR-097.
            if tenant_id.is_consumer() {
                TenantId::for_consumer_user(sub).unwrap_or_else(|_| tenant_id.clone())
            } else {
                tenant_id.clone()
            }
        }
        Some(identity) => match &identity.identity_kind {
            IdentityKind::TenantUser { tenant_slug } => {
                // ADR-097 footgun #11 (Phase 3 finding): a malformed
                // `tenant_slug` MUST NOT silently collapse onto
                // `TenantId::consumer()` — that would route a tenant
                // user's HTTP requests into the shared consumer tenant.
                // Fail closed onto `TenantId::system()` (no application
                // rights) and emit a structured warning. The
                // tenant_context middleware rejects malformed slugs
                // upstream with 401, but this helper is reached by code
                // paths that bypass the middleware (e.g. tests, exempt
                // paths) so it must also be safe.
                match TenantId::from_realm_slug(tenant_slug) {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::warn!(
                            sub = %identity.sub,
                            tenant_slug = %tenant_slug,
                            error = %e,
                            "tenant_slug rejected; failing closed onto TenantId::system()"
                        );
                        TenantId::system()
                    }
                }
            }
            IdentityKind::Operator { .. } => TenantId::system(),
            IdentityKind::ServiceAccount { .. } => TenantId::system(),
            IdentityKind::Workload { tenant_id, .. } => tenant_id.clone(),
            IdentityKind::ConsumerUser { .. } => unreachable!("handled above"),
        },
        None => TenantId::default(),
    }
}

/// Resolve the effective tenant for a request, honoring `X-Tenant-Id` header
/// delegation when the caller is a service account.
///
/// Service accounts authenticate as `aegis-system` by default. When they
/// supply `X-Tenant-Id`, that value becomes the effective tenant so that the
/// worker can operate on behalf of a user-owned tenant (e.g. when the
/// Temporal worker looks up agents deployed in a user tenant).
///
/// All other identity kinds are unaffected — their tenant is always derived
/// solely from the JWT claims via [`tenant_id_from_identity`].
///
/// Delegates to the canonical domain-layer gate [`resolve_effective_tenant`]
/// (ADR-100).
pub(crate) fn tenant_id_from_request(
    identity: Option<&UserIdentity>,
    delegation_tenant_id: Option<&str>,
) -> TenantId {
    resolve_effective_tenant(identity, delegation_tenant_id)
}

/// Returns true iff the authenticated identity is an `IdentityKind::Operator`.
///
/// Cross-tenant aggregation MUST only be reachable to operators. Non-operator
/// identities (`TenantUser`, `ConsumerUser`, `ServiceAccount`) and missing
/// identities MUST get `false` so handlers fall through to their tenant-scoped
/// path. Service accounts are deliberately NOT treated as operators here —
/// they have their own tenant-delegation path (ADR-100); cross-tenant *reads*
/// require explicit operator privilege.
pub(crate) fn is_operator(identity: Option<&UserIdentity>) -> bool {
    matches!(
        identity.map(|i| &i.identity_kind),
        Some(IdentityKind::Operator { .. })
    )
}

/// Whether the authenticated identity writes a global workflow or agent:
/// registering or deploying one with a global scope, updating or deleting
/// one, or changing a definition's scope to or from global (AEGIS
/// security-audits/020). Only an operator whose role
/// [`AegisRole::changes_scope`] (`aegis:operator` or `aegis:admin`), never
/// `aegis:readonly`, whatever API scopes its key holds (AEGIS DEC-97 c4,
/// DEC-76 CLAUSE-706; Jeshua, aegis-architecture Q-4; ITEM-190, ITEM-227).
///
/// [`AegisRole::changes_scope`]: aegis_orchestrator_core::domain::iam::AegisRole::changes_scope
pub(crate) fn writes_global_definitions(identity: Option<&UserIdentity>) -> bool {
    matches!(
        identity.map(|i| &i.identity_kind),
        Some(IdentityKind::Operator { aegis_role }) if aegis_role.changes_scope()
    )
}

/// Refuse a request that writes a global workflow or agent unless its
/// identity [`writes_global_definitions`] (AEGIS security-audits/020,
/// DEC-97 c4): 403 with [`GLOBAL_SCOPE_OPERATOR_ONLY`]. A tenant user, a
/// consumer user, a service account, an `aegis:readonly` operator and a
/// request with no identity are each refused.
///
/// [`GLOBAL_SCOPE_OPERATOR_ONLY`]: aegis_orchestrator_core::domain::global_scope::GLOBAL_SCOPE_OPERATOR_ONLY
pub(crate) fn refuse_global_write(
    writes_global: bool,
    identity: Option<&UserIdentity>,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    aegis_orchestrator_core::domain::global_scope::refuse_global_write_unless_operator(
        writes_global,
        writes_global_definitions(identity),
    )
    .map_err(|sentence| {
        (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": sentence})),
        )
    })
}

/// The requester of a REST scope change: whether it may change a scope
/// comes from the authenticated identity alone (AEGIS security-audits/020),
/// an operator whose role is `aegis:operator` or `aegis:admin`, never
/// `aegis:readonly` (AEGIS DEC-97 c4, DEC-76 c5).
pub(crate) fn scope_change_requester(
    identity: Option<&UserIdentity>,
    tenant_id: TenantId,
) -> aegis_orchestrator_core::application::scope_requester::ScopeChangeRequester {
    aegis_orchestrator_core::application::scope_requester::ScopeChangeRequester {
        user_id: identity.map(|i| i.sub.clone()).unwrap_or_default(),
        tenant_id,
        operator: writes_global_definitions(identity),
    }
}

/// An agent or workflow saved with a `profile` names one of its saver's
/// own, and a platform-wide one names none (AEGIS ADR-140 Updates,
/// 2026-12-13, D-b revised item 4 (d)): refused with the sentence, 400,
/// before anything is saved.
pub(crate) async fn refuse_definition_profile(
    state: &crate::daemon::state::AppState,
    tenant_id: &TenantId,
    identity: Option<&UserIdentity>,
    profile: Option<uuid::Uuid>,
    platform_wide: bool,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let person = aegis_orchestrator_core::application::execution::person_sub(identity);
    let profiles = state.profile_service.as_ref().map(|profiles| {
        profiles.as_ref() as &dyn aegis_orchestrator_core::application::profile_service::RunProfiles
    });
    aegis_orchestrator_core::application::profile_chain::check_definition_profile(
        profiles,
        tenant_id,
        person.as_deref(),
        profile,
        platform_wide,
    )
    .await
    .map_err(|sentence| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": sentence })),
        )
    })
}

/// A start naming a profile and its own `contexts` names only connections
/// of that profile (AEGIS ADR-140 D10, relaxed by the Updates,
/// 2026-12-13): one outside it is refused with the profile named, 400,
/// before anything starts. A `profile` that is not one profile id is left
/// for the start to refuse with its sentence.
pub(crate) async fn refuse_contexts_outside_profile(
    state: &crate::daemon::state::AppState,
    tenant_id: &TenantId,
    identity: Option<&UserIdentity>,
    profile: Option<&serde_json::Value>,
    contexts: Option<&serde_json::Value>,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    use aegis_orchestrator_core::application::profile_chain::{
        contexts_outside_chain, ChainRefusal,
    };
    let Some(profile) = profile
        .and_then(|p| aegis_orchestrator_core::domain::execution::read_profile_value(p).ok())
    else {
        return Ok(());
    };
    let person = aegis_orchestrator_core::application::execution::person_sub(identity);
    let profiles = state.profile_service.as_ref().map(|profiles| {
        profiles.as_ref() as &dyn aegis_orchestrator_core::application::profile_service::RunProfiles
    });
    let chain = aegis_orchestrator_core::domain::execution::ProfileChain::of(Some(profile), []);
    let refused = |status: StatusCode, sentence: String| {
        (status, Json(serde_json::json!({ "error": sentence })))
    };
    match contexts_outside_chain(profiles, tenant_id, person.as_deref(), &chain, contexts).await {
        Ok(None) => Ok(()),
        Ok(Some(sentence)) | Err(ChainRefusal::Refused(sentence)) => {
            Err(refused(StatusCode::BAD_REQUEST, sentence))
        }
        Err(ChainRefusal::Failed(reason)) => {
            Err(refused(StatusCode::INTERNAL_SERVER_ERROR, reason))
        }
    }
}

/// Read the `TenantId` resolved by the `tenant_context_middleware` (ADR-056 /
/// ADR-111) out of the request's extensions.
///
/// The middleware always inserts a `TenantId` for non-exempt paths; if the
/// extension is somehow missing (tests bypassing the middleware, misconfigured
/// router), fall back to the caller's JWT-derived tenant so handlers still
/// behave deterministically.
pub(crate) fn resolved_tenant(
    request: &axum::extract::Request,
    identity: Option<&UserIdentity>,
) -> TenantId {
    request
        .extensions()
        .get::<TenantId>()
        .cloned()
        .unwrap_or_else(|| tenant_id_from_identity(identity))
}

pub(crate) fn bounded_limit(limit: Option<usize>, default: usize, maximum: usize) -> usize {
    limit.unwrap_or(default).min(maximum).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::iam::{AegisRole, ZaruTier};

    fn operator_identity(role: AegisRole) -> UserIdentity {
        UserIdentity {
            sub: "op-1".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::Operator { aegis_role: role },
        }
    }

    fn service_account_identity() -> UserIdentity {
        UserIdentity {
            sub: "svc-1".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".into(),
            },
        }
    }

    fn consumer_user_identity() -> UserIdentity {
        UserIdentity {
            sub: "user-1".into(),
            realm_slug: "zaru-consumer".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::consumer(),
            },
        }
    }

    fn tenant_user_identity(slug: &str) -> UserIdentity {
        UserIdentity {
            sub: "tu-1".into(),
            realm_slug: format!("tenant-{slug}"),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: slug.into(),
            },
        }
    }

    // Gap 100-4 regression tests: service account delegation via X-Tenant-Id

    #[test]
    fn service_account_with_delegation_slug_returns_that_tenant() {
        let identity = service_account_identity();
        let result = tenant_id_from_request(Some(&identity), Some("u-abc"));
        assert_eq!(result.as_str(), "u-abc");
    }

    #[test]
    fn service_account_with_empty_delegation_returns_system() {
        let identity = service_account_identity();
        let result = tenant_id_from_request(Some(&identity), Some(""));
        assert_eq!(result, TenantId::system());
    }

    #[test]
    fn service_account_with_no_delegation_returns_system() {
        let identity = service_account_identity();
        let result = tenant_id_from_request(Some(&identity), None);
        assert_eq!(result, TenantId::system());
    }

    #[test]
    fn consumer_user_ignores_delegation_header() {
        let identity = consumer_user_identity();
        // Header must be silently ignored for non-service-account identities.
        let result = tenant_id_from_request(Some(&identity), Some("u-abc"));
        assert_eq!(result, TenantId::consumer());
    }

    #[test]
    fn tenant_user_ignores_delegation_header() {
        let identity = tenant_user_identity("acme");
        let result = tenant_id_from_request(Some(&identity), Some("u-abc"));
        assert_eq!(result.as_str(), "acme");
    }

    #[test]
    fn none_identity_with_delegation_returns_default() {
        // Unauthenticated caller: header is meaningless, return default tenant.
        let result = tenant_id_from_request(None, Some("u-abc"));
        assert_eq!(result, TenantId::default());
    }

    // is_operator helper regression tests.

    #[test]
    fn is_operator_true_for_operator_identity() {
        for role in [AegisRole::Admin, AegisRole::Operator, AegisRole::Readonly] {
            let id = operator_identity(role);
            assert!(is_operator(Some(&id)));
        }
    }

    #[test]
    fn is_operator_false_for_consumer_user() {
        let id = consumer_user_identity();
        assert!(!is_operator(Some(&id)));
    }

    #[test]
    fn is_operator_false_for_tenant_user() {
        let id = tenant_user_identity("acme");
        assert!(!is_operator(Some(&id)));
    }

    #[test]
    fn is_operator_false_for_service_account() {
        // Deliberate: service accounts are not operators. ADR-100 governs
        // service-account tenant delegation; cross-tenant reads still
        // require explicit operator privilege.
        let id = service_account_identity();
        assert!(!is_operator(Some(&id)));
    }

    #[test]
    fn is_operator_false_for_missing_identity() {
        // Fail-closed: unauthenticated callers are never operators.
        assert!(!is_operator(None));
    }

    /// AEGIS operations/known-defects-7: the volume, git, script and canvas
    /// handlers wrote the literal owner "anonymous" for a caller with no
    /// identity. They refuse such a call 401 and own by the caller's subject.
    #[test]
    fn a_call_with_no_identity_is_refused_and_never_given_an_owner() {
        let (status, Json(body)) = require_identity(None).expect_err("no identity is refused");
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            serde_json::json!({ "error": "authentication_required" })
        );

        let consumer = consumer_user_identity();
        let caller = require_identity(Some(&consumer)).expect("an identity is admitted");
        assert_eq!(owner_of(caller), "user-1");
        assert_eq!(zaru_tier_of(caller), ZaruTier::Free);
        assert_eq!(
            zaru_tier_of(&operator_identity(AegisRole::Operator)),
            ZaruTier::Enterprise
        );
    }

    /// A workflow request acts in the active team workspace the tenant
    /// middleware admitted, and otherwise in the caller's own tenant, as
    /// before: a non-team value (the caller's own, or none) changes nothing.
    #[test]
    fn a_workflow_request_acts_in_the_admitted_team_workspace() {
        let person =
            crate::daemon::handlers::test_support::consumer("8d6e5f2a-0000-4000-8000-000000000001");
        let own = tenant_id_from_identity(Some(&person));
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        assert_eq!(tenant_for_request(Some(&person), Some(&team)), team);
        assert_eq!(tenant_for_request(Some(&person), None), own);
        assert_eq!(tenant_for_request(Some(&person), Some(&own)), own);
        assert_eq!(
            tenant_for_request(Some(&person), Some(&TenantId::system())),
            own
        );
    }
}

/// AEGIS security-audits/020: every route that writes a global workflow or
/// agent refuses a non-operator with 403 and the sentence.
#[cfg(test)]
pub(crate) mod global_scope_identities {
    use super::*;
    use aegis_orchestrator_core::domain::iam::AegisRole;

    fn identity(kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: "sub-1".to_string(),
            realm_slug: "realm".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind,
        }
    }

    pub(crate) fn operator() -> UserIdentity {
        identity(IdentityKind::Operator {
            aegis_role: AegisRole::Operator,
        })
    }

    /// An operator whose role is `aegis:readonly` (AEGIS DEC-97 c4).
    pub(crate) fn readonly_operator() -> UserIdentity {
        identity(IdentityKind::Operator {
            aegis_role: AegisRole::Readonly,
        })
    }

    pub(crate) fn service_account() -> UserIdentity {
        identity(IdentityKind::ServiceAccount {
            client_id: "zaru-backend".to_string(),
        })
    }

    pub(crate) fn tenant_user() -> UserIdentity {
        identity(IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        })
    }

    pub(crate) fn consumer() -> UserIdentity {
        identity(IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: TenantId::from_realm_slug("u-1").unwrap(),
        })
    }

    /// Every identity that is not an operator, and no identity.
    pub(crate) fn non_operators() -> Vec<Option<UserIdentity>> {
        vec![
            Some(consumer()),
            Some(tenant_user()),
            Some(service_account()),
            None,
        ]
    }

    /// The refusal is 403 with the sentence.
    pub(crate) fn assert_refused(refusal: (StatusCode, Json<serde_json::Value>)) {
        assert_eq!(refusal.0, StatusCode::FORBIDDEN);
        assert_eq!(
            refusal.1 .0["error"],
            aegis_orchestrator_core::domain::global_scope::GLOBAL_SCOPE_OPERATOR_ONLY
        );
    }

    #[test]
    fn a_global_write_is_refused_to_every_non_operator() {
        for who in non_operators() {
            assert_refused(refuse_global_write(true, who.as_ref()).expect_err("refused"));
        }
        refuse_global_write(true, Some(&operator())).expect("an operator writes global");
        refuse_global_write(false, Some(&consumer())).expect("anyone writes their own tenant");
    }

    /// AEGIS DEC-97 c4 and DEC-76 CLAUSE-706 (Jeshua, aegis-architecture
    /// Q-4; ITEM-227): a global write is an `aegis:operator`'s or an
    /// `aegis:admin`'s. An `aegis:readonly` operator holding
    /// `workflow:deploy` is refused with 403 and the sentence, and still
    /// writes its own tenant.
    #[test]
    fn a_readonly_operator_writes_no_global_definition() {
        assert_refused(refuse_global_write(true, Some(&readonly_operator())).expect_err("refused"));
        for role in [AegisRole::Admin, AegisRole::Operator] {
            let who = identity(IdentityKind::Operator {
                aegis_role: role.clone(),
            });
            assert!(
                refuse_global_write(true, Some(&who)).is_ok(),
                "an {role:?} operator writes global"
            );
        }
        assert!(refuse_global_write(false, Some(&readonly_operator())).is_ok());
    }

    #[test]
    fn a_scope_change_requester_is_an_operator_only_by_identity() {
        let tenant = TenantId::from_realm_slug("u-1").unwrap();
        for who in non_operators() {
            assert!(
                !scope_change_requester(who.as_ref(), tenant.clone()).operator,
                "{who:?}"
            );
        }
        assert!(scope_change_requester(Some(&operator()), tenant).operator);
    }

    /// AEGIS DEC-97 c4 and DEC-76 c5 (Jeshua, aegis-architecture Q-4): a REST
    /// scope change (`POST /v1/workflows/{name}/scope`) is an
    /// `aegis:operator`'s or an `aegis:admin`'s; an `aegis:readonly` operator
    /// holding `workflow:deploy` is refused by the scope service.
    #[test]
    fn a_readonly_operator_is_no_scope_change_requester() {
        let tenant = TenantId::from_realm_slug("u-1").unwrap();
        for (role, may) in [
            (AegisRole::Admin, true),
            (AegisRole::Operator, true),
            (AegisRole::Readonly, false),
        ] {
            let who = identity(IdentityKind::Operator {
                aegis_role: role.clone(),
            });
            assert_eq!(
                scope_change_requester(Some(&who), tenant.clone()).operator,
                may,
                "an {role:?} operator"
            );
        }
    }
}
