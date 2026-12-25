// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! aegis-architecture ITEM-183: `PUT /v1/host-state-secrets/{*path}` writes
//! a team's host state secret only for the team's owner or an admin, fails
//! closed when the role cannot be read, and writes one `vault.secret_written`
//! row (ADR-150 V7) for every write, answered or refused. Before the fix any
//! active member of the team replaced the secret, with no audit row, and the
//! new value reached the team's edge hosts at their next apply.

use super::*;
use crate::application::edge::dispatch_to_edge::DispatchToEdgeService;
use crate::application::edge::fleet::{FleetDispatcher, FleetRegistry};
use crate::application::host_state_service::HostStateService;
use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{
    EdgeDaemon, EdgeDaemonRepository, EdgeGroup, EdgeGroupRepoError, EdgeGroupRepository,
};
use crate::domain::host_state::{HostState, HostStateManifest, HostStateRepository};
use crate::domain::repository::RepositoryError;
use crate::domain::team::{Membership, MembershipRepository, MembershipRole, Team, TeamRepository};
use crate::domain::vault_audit::{VaultAction, VaultAuditRow, VaultAuditSink};
use crate::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use crate::presentation::tenant_middleware::tests::{
    consumer_identity, InMemoryMembershipRepo, InMemoryTeamRepo,
};
use axum::body::Body;
use axum::http::Request as HttpRequest;
use axum::middleware::{from_fn, Next};
use tower::ServiceExt;

const PATH: &str = "ssh/appliance-1";

struct NoEdges;

#[async_trait::async_trait]
impl EdgeDaemonRepository for NoEdges {
    async fn update_public_key(&self, _: &NodeId, _: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }
    async fn upsert(&self, _: &EdgeDaemon) -> anyhow::Result<()> {
        Ok(())
    }
    async fn get(&self, _: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        Ok(None)
    }
    async fn list_by_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(vec![])
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(vec![])
    }
    async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
        Ok(())
    }
    async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_capabilities(
        &self,
        _: &NodeId,
        _: &crate::domain::edge::EdgeCapabilities,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
        Ok(())
    }
}

struct NoGroups;

#[async_trait::async_trait]
impl EdgeGroupRepository for NoGroups {
    async fn create(&self, _: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        Ok(())
    }
    async fn get(&self, _: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
        Ok(None)
    }
    async fn list_by_tenant(&self, _: &TenantId) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(vec![])
    }
    async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(vec![])
    }
    async fn update(&self, _: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        Ok(())
    }
    async fn delete(&self, _: &EdgeGroupId) -> Result<(), EdgeGroupRepoError> {
        Ok(())
    }
}

struct NoStates;

#[async_trait::async_trait]
impl HostStateRepository for NoStates {
    async fn save_version(
        &self,
        _: &TenantId,
        _: &str,
        _: &HostStateManifest,
        _: &str,
    ) -> Result<HostState, RepositoryError> {
        Err(RepositoryError::Database("not exercised".into()))
    }
    async fn get_active(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<HostState>, RepositoryError> {
        Ok(None)
    }
    async fn list_active(&self, _: &TenantId) -> Result<Vec<HostState>, RepositoryError> {
        Ok(vec![])
    }
    async fn archive(&self, _: &TenantId, _: &str) -> Result<bool, RepositoryError> {
        Ok(false)
    }
}

/// A team whose owner is `owner`, with `admin` an admin and `member` a
/// member, and the state of the edge routes over it.
struct World {
    state: EdgeApiState,
    host_states: Arc<HostStateService>,
    audit: Arc<InMemoryVaultAuditSink>,
    team: TenantId,
}

fn world(with_team_store: bool) -> World {
    let teams = Arc::new(InMemoryTeamRepo::default());
    let memberships = Arc::new(InMemoryMembershipRepo::default());
    let team = Team::provision(
        "Infra".into(),
        "owner".into(),
        crate::domain::tenancy::TenantTier::Pro,
    )
    .unwrap();
    let tenant = team.tenant_id.clone();
    let team_id = team.id;
    teams.insert(team);
    for (sub, role) in [
        ("owner", MembershipRole::Owner),
        ("admin", MembershipRole::Admin),
        ("member", MembershipRole::Member),
    ] {
        memberships.insert(Membership::new_active(team_id, sub.into(), role));
    }

    let edges: Arc<dyn EdgeDaemonRepository> = Arc::new(NoEdges);
    let groups: Arc<dyn EdgeGroupRepository> = Arc::new(NoGroups);
    let registry = EdgeConnectionRegistry::new();
    let resolver = Arc::new(EdgeFleetResolver::new(
        edges.clone(),
        groups.clone(),
        registry.clone(),
        Arc::new(crate::domain::edge_spoke::InMemorySpokeRepository::default()),
    ));
    let dispatch = Arc::new(DispatchToEdgeService::new(edges.clone(), registry.clone()));
    let dispatcher = Arc::new(FleetDispatcher::new(dispatch, FleetRegistry::new()));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
    ));
    let host_states = Arc::new(HostStateService::new(
        Arc::new(NoStates),
        resolver.clone(),
        dispatcher,
        Some(secrets),
    ));
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let state = EdgeApiState {
        edge_repo: edges,
        group_service: Arc::new(ManageGroupsService::new(groups)),
        resolver,
        connection_registry: registry,
        host_states: Some(host_states.clone()),
        provider_states: None,
        sealed: None,
        enrollment_issues: None,
        vault_audit: audit.clone() as Arc<dyn VaultAuditSink>,
        teams: with_team_store.then(|| teams.clone() as Arc<dyn TeamRepository>),
        memberships: with_team_store.then(|| memberships.clone() as Arc<dyn MembershipRepository>),
        secret_writes: None,
    };
    World {
        state,
        host_states,
        audit,
        team: tenant,
    }
}

/// `PUT /v1/host-state-secrets/{PATH}` in `tenant` as `sub` (no identity
/// when `None`), writing `private_key = value`.
async fn put(w: &World, sub: Option<&str>, value: &str) -> StatusCode {
    let identity = sub.map(consumer_identity);
    let tenant = w.team.clone();
    let app = router(w.state.clone()).layer(from_fn(
        move |mut req: axum::extract::Request, next: Next| {
            let identity = identity.clone();
            let tenant = tenant.clone();
            async move {
                if let Some(identity) = identity {
                    req.extensions_mut().insert(identity);
                }
                req.extensions_mut().insert(tenant);
                next.run(req).await
            }
        },
    ));
    let body = serde_json::json!({ "fields": { "private_key": value } }).to_string();
    let req = HttpRequest::builder()
        .method("PUT")
        .uri(format!("/v1/host-state-secrets/{PATH}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    app.oneshot(req).await.unwrap().status()
}

fn outcomes(rows: &[VaultAuditRow]) -> Vec<(String, String)> {
    rows.iter()
        .map(|r| {
            assert_eq!(r.action, VaultAction::SecretWritten, "{r:?}");
            assert!(
                r.target_resource.ends_with(&format!("host-states/{PATH}")),
                "{r:?}"
            );
            assert!(
                !r.after_state.to_string().contains("Mk7"),
                "no value in the audit row: {r:?}"
            );
            (
                r.actor_id.clone(),
                r.after_state["outcome"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_member_cannot_put_a_team_host_state_secret() {
    let w = world(true);
    assert_eq!(
        put(&w, Some("member"), "Mk7-member").await,
        StatusCode::FORBIDDEN
    );
    assert!(
        w.host_states.secret_fields(&w.team, PATH).await.is_err(),
        "the member's write stored nothing"
    );
    assert_eq!(
        put(&w, Some("owner"), "Mk7-owner").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(&w, Some("admin"), "Mk7-admin").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(&w, Some("member"), "Mk7-member-again").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        w.host_states.secret_fields(&w.team, PATH).await.unwrap(),
        vec!["private_key".to_string()]
    );
    assert_eq!(
        outcomes(&w.audit.rows().await),
        vec![
            ("member".into(), "host_state_secret_role".into()),
            ("owner".into(), "answered".into()),
            ("admin".into(), "answered".into()),
            ("member".into(), "host_state_secret_role".into()),
        ]
    );
}

#[tokio::test]
async fn a_team_write_fails_closed_without_the_membership_store() {
    let w = world(false);
    assert_eq!(
        put(&w, Some("owner"), "Mk7-owner").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(w.host_states.secret_fields(&w.team, PATH).await.is_err());
    assert_eq!(
        outcomes(&w.audit.rows().await),
        vec![("owner".into(), "membership_unavailable".into())]
    );
}

#[tokio::test]
async fn a_write_without_an_identity_is_refused_and_audited() {
    let w = world(true);
    assert_eq!(put(&w, None, "Mk7-anon").await, StatusCode::UNAUTHORIZED);
    assert!(w.host_states.secret_fields(&w.team, PATH).await.is_err());
    assert_eq!(
        outcomes(&w.audit.rows().await),
        vec![("anonymous".into(), "authentication_required".into())]
    );
}
