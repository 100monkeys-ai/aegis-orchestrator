// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # IAM/OIDC gRPC Auth Interceptor (ADR-041)
//!
//! Tonic interceptor that validates IAM/OIDC Bearer JWTs on incoming gRPC calls.
//! Exempted methods are configured via `spec.grpc_auth.exempt_methods` in
//! `aegis-config.yaml`, each as the full path gRPC serves the method at,
//! `/<package>.<Service>/<Method>`: `/aegis.runtime.v1.AegisRuntime/<Method>`
//! for the main service, `/aegis.cluster.v1.NodeClusterService/<Method>` for
//! the cluster service. An entry in any other form matches nothing.
//!
//! When authentication succeeds, the resolved [`UserIdentity`] is inserted into
//! the request's extensions so downstream handlers can access it.
//!
//! ## Tenant Injection (gap 056-10)
//!
//! After JWT validation, [`validate_grpc_request`] derives a [`TenantId`] from
//! the validated identity and inserts it into the request extensions.  Operator
//! callers may supply an `x-aegis-tenant` metadata key to override the derived
//! tenant (same semantics as the HTTP `X-Aegis-Tenant` header).

use crate::domain::iam::{is_connection_scope, IdentityKind, IdentityProvider, UserIdentity};
use crate::domain::node_config::GrpcAuthConfig;
use crate::domain::tenant::TenantId;
use crate::presentation::keycloak_auth::ScopeGuard;
use crate::presentation::tenant_middleware::{
    colony_refusal, derive_tenant_id, grpc_team_tenant, ColonyRefusal, TeamSwitchRefusal,
    TeamTenantRefusal, TenantMiddlewareState,
};
use std::collections::HashSet;
use std::sync::Arc;
use tonic::{Request, Status};
use tracing::warn;

/// gRPC interceptor that validates IAM/OIDC Bearer JWTs.
///
/// Installed on the tonic server via `InterceptedService` when
/// `spec.grpc_auth.enabled` is `true` in the node config.
#[derive(Clone)]
pub struct GrpcIamAuthInterceptor {
    iam_service: Arc<dyn IdentityProvider>,
    exempt_methods: HashSet<String>,
    /// ADR-111: the team domain, so a consumer's forwarded team tenant is
    /// honoured when they are an active member, and refused otherwise.
    /// It is what the tenant middleware decides with, so both decide alike.
    team_access: Option<TenantMiddlewareState>,
}

impl GrpcIamAuthInterceptor {
    /// Create a new interceptor from config.
    pub fn new(iam_service: Arc<dyn IdentityProvider>, config: &GrpcAuthConfig) -> Self {
        Self {
            iam_service,
            exempt_methods: config.exempt_methods.iter().cloned().collect(),
            team_access: None,
        }
    }

    /// ADR-111 on gRPC: honour a consumer's `x-aegis-tenant` team tenant,
    /// forwarded by the core that already admitted the team switch, when
    /// the caller is an active member of that team and it is not suspended.
    pub fn with_team_access(mut self, state: TenantMiddlewareState) -> Self {
        self.team_access = Some(state);
        self
    }

    /// Check if a gRPC method path is exempt from authentication.
    fn is_exempt(&self, method: &str) -> bool {
        self.exempt_methods.contains(method)
    }

    /// Extract and validate the Bearer token from gRPC metadata.
    /// This is the synchronous portion — it extracts the token string.
    /// The actual async validation must be handled at the service layer.
    pub fn extract_bearer_token<T>(&self, request: &Request<T>) -> Option<String> {
        request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|s| s.to_string())
    }
}

/// Validate a gRPC request asynchronously using the interceptor's IAM service.
///
/// Since `tonic::Interceptor` is synchronous, this function is intended to be called
/// from within the async gRPC handler methods. The handler calls this before processing
/// the request and rejects with `Status::Unauthenticated` if validation fails.
///
/// ## Return value
///
/// Returns `Ok(None)` for exempt methods (no auth required). For authenticated calls,
/// returns `Ok(Some((identity, tenant_id, scope_guard)))` where `tenant_id` is derived
/// from the identity or overridden via the `x-aegis-tenant` metadata key (admin only),
/// and `scope_guard` carries the resource:action scopes extracted from the JWT "scope" claim.
pub async fn validate_grpc_request<T>(
    interceptor: &GrpcIamAuthInterceptor,
    request: &Request<T>,
    method: &str,
) -> Result<Option<(UserIdentity, TenantId, ScopeGuard)>, Status> {
    // Check exemption
    if interceptor.is_exempt(method) {
        return Ok(None);
    }

    // Extract bearer token
    let token = interceptor.extract_bearer_token(request).ok_or_else(|| {
        warn!(method, "gRPC request missing Authorization header");
        Status::unauthenticated("Missing Authorization header")
    })?;

    // Validate JWT
    let validated = interceptor
        .iam_service
        .validate_token(&token)
        .await
        .map_err(|e| {
            warn!(method, error = %e, "gRPC JWT validation failed");
            Status::unauthenticated(format!("Token validation failed: {e}"))
        })?;

    // The resource:action scopes of the JWT "scope" claim.
    let scope_str = validated
        .raw_claims
        .get("scope")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // A connected app's token reaches no gRPC method: it acts only over the
    // routes that hold it to its connection.
    if is_connection_scope(scope_str) {
        warn!(method, "an MCP connection's token refused on gRPC");
        return Err(Status::unauthenticated(
            "This sign-in belongs to a connected app, and a connected app cannot make this call. Sign in yourself to make it.",
        ));
    }
    let scopes: Vec<String> = scope_str.split_whitespace().map(String::from).collect();
    let scope_guard = ScopeGuard(scopes);

    let identity = validated.identity;

    // Derive tenant from identity, then check for admin override via x-aegis-tenant metadata.
    let base_tenant = derive_tenant_id(&identity);
    let tenant_id = if let IdentityKind::Operator { ref aegis_role } = identity.identity_kind {
        if aegis_role.is_admin() {
            if let Some(override_val) = request.metadata().get("x-aegis-tenant") {
                if let Ok(slug_str) = override_val.to_str() {
                    TenantId::from_realm_slug(slug_str).unwrap_or(base_tenant)
                } else {
                    base_tenant
                }
            } else {
                base_tenant
            }
        } else {
            base_tenant
        }
    } else {
        match request
            .metadata()
            .get("x-aegis-tenant")
            .and_then(|v| v.to_str().ok())
            .filter(|v| *v != base_tenant.as_str())
        {
            None => base_tenant,
            Some(requested) => {
                consumer_team_tenant(
                    interceptor.team_access.as_ref(),
                    &identity,
                    requested,
                    method,
                )
                .await?
            }
        }
    };

    // A tenant reached any other way (an administrator's override, a
    // token's own) is held to the same suspension, as over REST.
    if let Some(state) = interceptor.team_access.as_ref() {
        let refusal = colony_refusal(state, &axum::http::Method::POST, method, &tenant_id).await;
        if let Some(refusal) = refusal {
            return Err(closed(refusal));
        }
    }

    Ok(Some((identity, tenant_id, scope_guard)))
}

/// ADR-111: a consumer or tenant user may act in a team tenant they are an
/// active member of. A request naming any other tenant is refused, never
/// served in the caller's own tenant: the caller asked for the team, and a
/// result in another tenant would be wrong without saying so. Whether they
/// may is decided where REST decides it ([`grpc_team_tenant`]).
async fn consumer_team_tenant(
    team_access: Option<&TenantMiddlewareState>,
    identity: &UserIdentity,
    requested: &str,
    method: &str,
) -> Result<TenantId, Status> {
    let refuse = || Status::permission_denied("You are not an active member of this team.");
    if !matches!(
        identity.identity_kind,
        IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. }
    ) {
        return Err(refuse());
    }
    let Some(state) = team_access else {
        warn!(
            method,
            "gRPC team tenant requested but the team domain is not wired here"
        );
        return Err(refuse());
    };
    grpc_team_tenant(state, identity, requested, method)
        .await
        .map_err(|refusal| match refusal {
            TeamTenantRefusal::Colony(refusal) => closed(refusal),
            TeamTenantRefusal::Switch(TeamSwitchRefusal::Internal) => Status::internal(UNREAD),
            TeamTenantRefusal::Switch(_) | TeamTenantRefusal::Key(_) => refuse(),
        })
}

/// The answer to a call in a suspended team (ADR-111 clause 6).
const SUSPENDED: &str = "This team is suspended: no plan pays for it. Its owner can open it again with their own Business or Enterprise plan.";

/// The answer to a call in a team that could not be read.
const UNREAD: &str = "The team could not be read. Try again.";

/// Why a call may not act in a team now. One whose status could not be read
/// is never told as suspended.
fn closed(refusal: ColonyRefusal) -> Status {
    match refusal {
        ColonyRefusal::Suspended(_) => Status::failed_precondition(SUSPENDED),
        ColonyRefusal::Unread => Status::internal(UNREAD),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> GrpcAuthConfig {
        GrpcAuthConfig {
            enabled: true,
            exempt_methods: vec!["/aegis.runtime.v1.AegisRuntime/IngestStimulus".to_string()],
        }
    }

    #[test]
    fn exempt_methods_checked_correctly() {
        // We can't create a real iam_service in unit tests without async,
        // but we can test the exemption logic.
        let config = test_config();
        let exempt: HashSet<String> = config.exempt_methods.iter().cloned().collect();

        assert!(exempt.contains("/aegis.runtime.v1.AegisRuntime/IngestStimulus"));
        assert!(!exempt.contains("/aegis.runtime.v1.AegisRuntime/ExecuteAgent"));
    }

    fn team_access(
        teams: Arc<crate::presentation::tenant_middleware::tests::InMemoryTeamRepo>,
        memberships: Arc<crate::presentation::tenant_middleware::tests::InMemoryMembershipRepo>,
    ) -> TenantMiddlewareState {
        TenantMiddlewareState {
            team_repo: Some(teams),
            membership_repo: Some(memberships),
            event_bus: Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            team_access: Default::default(),
        }
    }

    /// aegis-architecture ITEM-344: a suspended team is closed over gRPC as it
    /// is over REST (AEGIS ADR-111 clause 6), and the answer says why.
    #[tokio::test]
    async fn a_suspended_team_is_closed_to_its_members() {
        use crate::domain::team::{Membership, MembershipRole, Team};
        use crate::presentation::tenant_middleware::tests::consumer_identity;
        let mut team = Team::provision(
            "Acme".into(),
            "owner".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        team.suspend().unwrap();
        let slug = team.slug.as_str().to_string();
        let (teams, memberships) = (Arc::default(), Arc::default());
        let access = team_access(Arc::clone(&teams), Arc::clone(&memberships));
        memberships.insert(Membership::new_active(
            team.id,
            "owner".into(),
            MembershipRole::Owner,
        ));
        teams.insert(team);

        let refused = consumer_team_tenant(Some(&access), &consumer_identity("owner"), &slug, "m")
            .await
            .expect_err("a suspended team was entered");
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(refused.message().contains("suspended"), "{refused}");

        // Who is not a member is told nothing of the team's state.
        let outsider =
            consumer_team_tenant(Some(&access), &consumer_identity("someone"), &slug, "m").await;
        assert_eq!(outsider.unwrap_err().code(), tonic::Code::PermissionDenied);
    }

    /// Signs in an administrator, whatever the token.
    struct AnAdministrator;

    #[async_trait::async_trait]
    impl IdentityProvider for AnAdministrator {
        async fn validate_token(
            &self,
            _: &str,
        ) -> Result<crate::domain::iam::ValidatedIdentityToken, crate::domain::iam::IamError>
        {
            Ok(crate::domain::iam::ValidatedIdentityToken {
                identity: UserIdentity {
                    sub: "op-1".into(),
                    realm_slug: "aegis-system".into(),
                    email: None,
                    email_verified: false,
                    name: None,
                    identity_kind: IdentityKind::Operator {
                        aegis_role: crate::domain::iam::AegisRole::Admin,
                    },
                },
                issued_at: chrono::Utc::now(),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
                raw_claims: serde_json::json!({}),
            })
        }
        fn resolve_tier(
            &self,
            _: &crate::domain::iam::ValidatedIdentityToken,
        ) -> Result<crate::domain::iam::ZaruTier, crate::domain::iam::IamError> {
            Ok(crate::domain::iam::ZaruTier::Free)
        }
        fn resolve_role(
            &self,
            _: &crate::domain::iam::ValidatedIdentityToken,
        ) -> Result<crate::domain::iam::AegisRole, crate::domain::iam::IamError> {
            Ok(crate::domain::iam::AegisRole::Admin)
        }
        fn known_realms(&self) -> Vec<crate::domain::iam::IdentityRealm> {
            Vec::new()
        }
    }

    /// An administrator's call that names `tenant`.
    async fn an_override_into(access: TenantMiddlewareState, tenant: &str) -> Result<(), Status> {
        let interceptor = GrpcIamAuthInterceptor::new(Arc::new(AnAdministrator), &test_config())
            .with_team_access(access);
        let mut request = Request::new(());
        let metadata = request.metadata_mut();
        metadata.insert("authorization", "Bearer t".parse().unwrap());
        metadata.insert("x-aegis-tenant", tenant.parse().unwrap());
        validate_grpc_request(&interceptor, &request, "m")
            .await
            .map(|_| ())
    }

    /// A team whose status could not be read is one to try again, not a
    /// suspended one. The membership is remembered, so the status is the only
    /// read.
    #[tokio::test]
    async fn a_team_that_cannot_be_read_is_not_told_as_suspended() {
        use crate::presentation::tenant_middleware::tests::{
            consumer_identity, UnreadableTeamRepo,
        };
        let team = crate::domain::team::Team::provision(
            "Acme".into(),
            "owner".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        let mut access = team_access(Arc::default(), Arc::default());
        access.team_repo = Some(Arc::new(UnreadableTeamRepo));
        access.team_access.remember_member(
            "owner",
            team.slug.as_str(),
            crate::application::request_context_cache::TeamAccess {
                team_id: team.id,
                tenant_id: team.tenant_id.clone(),
            },
            access.team_access.generation(),
        );

        let owner = consumer_identity("owner");
        let member = consumer_team_tenant(Some(&access), &owner, team.slug.as_str(), "m").await;
        assert_eq!(member.unwrap_err().code(), tonic::Code::Internal);

        let administrator = an_override_into(access, team.tenant_id.as_str()).await;
        assert_eq!(administrator.unwrap_err().code(), tonic::Code::Internal);
    }

    /// An administrator's override is held to the suspension, as over REST.
    #[tokio::test]
    async fn a_suspended_team_is_closed_to_an_administrators_override() {
        let mut team = crate::domain::team::Team::provision(
            "Acme".into(),
            "owner".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        let tenant = team.tenant_id.clone();
        let teams: Arc<crate::presentation::tenant_middleware::tests::InMemoryTeamRepo> =
            Arc::default();
        teams.insert(team.clone());
        let open = an_override_into(team_access(teams.clone(), Arc::default()), tenant.as_str());
        assert!(open.await.is_ok());

        team.suspend().unwrap();
        teams.insert(team);
        let closed = an_override_into(team_access(teams, Arc::default()), tenant.as_str()).await;
        assert_eq!(closed.unwrap_err().code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn a_forwarded_team_tenant_is_honoured_for_members_and_refused_otherwise() {
        use crate::domain::team::{Membership, MembershipRole, Team};
        use crate::presentation::tenant_middleware::tests::{
            consumer_identity, InMemoryMembershipRepo, InMemoryTeamRepo,
        };
        let teams = Arc::new(InMemoryTeamRepo::default());
        let memberships = Arc::new(InMemoryMembershipRepo::default());
        let team = Team::provision(
            "AEGIS Infrastructure".into(),
            "owner".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        let (slug, tenant, id) = (
            team.slug.as_str().to_string(),
            team.tenant_id.clone(),
            team.id,
        );
        teams.insert(team);
        memberships.insert(Membership::new_active(
            id,
            "owner".into(),
            MembershipRole::Owner,
        ));
        let access = team_access(teams, memberships);

        let got = consumer_team_tenant(Some(&access), &consumer_identity("owner"), &slug, "m")
            .await
            .expect("an active member acts in the team tenant");
        assert_eq!(got, tenant);

        let outsider =
            consumer_team_tenant(Some(&access), &consumer_identity("someone"), &slug, "m").await;
        assert_eq!(
            outsider.unwrap_err().code(),
            tonic::Code::PermissionDenied,
            "a non-member is refused, never served in their own tenant"
        );
        let unwired = consumer_team_tenant(None, &consumer_identity("owner"), &slug, "m").await;
        assert_eq!(unwired.unwrap_err().code(), tonic::Code::PermissionDenied);
    }
}
