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
use crate::application::host_state_service::{host_state_secret_path, HostStateService};
use crate::application::secret_write_service::{
    submission_aad, SecretStoreKind, SecretWriteService,
};
use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{
    EdgeDaemon, EdgeDaemonRepository, EdgeGroup, EdgeGroupRepoError, EdgeGroupRepository,
};
use crate::domain::host_state::{HostState, HostStateManifest, HostStateRepository};
use crate::domain::repository::RepositoryError;
use crate::domain::secrets::AccessContext;
use crate::domain::team::{Membership, MembershipRepository, MembershipRole, Team, TeamRepository};
use crate::domain::vault_audit::{VaultAction, VaultAuditRow, VaultAuditSink};
use crate::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use crate::infrastructure::secret_submission::seal;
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
    async fn get_version(
        &self,
        _: &TenantId,
        _: &str,
        _: i32,
    ) -> Result<Option<HostState>, RepositoryError> {
        Ok(None)
    }
    async fn list_versions(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Vec<crate::domain::state_versions::StateVersion>, RepositoryError> {
        Ok(vec![])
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
    secrets: Arc<SecretsManager>,
    writes: Arc<SecretWriteService>,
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
        Some(secrets.clone()),
    ));
    let writes = Arc::new(SecretWriteService::new(secrets.clone()));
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
        secret_writes: Some(writes.clone()),
    };
    World {
        state,
        host_states,
        audit,
        team: tenant,
        secrets,
        writes,
    }
}

/// `PUT /v1/host-state-secrets/{PATH}` in `tenant` as `sub` (no identity
/// when `None`), writing `private_key = value`.
async fn put(w: &World, sub: Option<&str>, value: &str) -> StatusCode {
    let body = serde_json::json!({ "fields": { "private_key": value } });
    put_body(w, sub, body).await
}

async fn put_body(w: &World, sub: Option<&str>, body: serde_json::Value) -> StatusCode {
    answer(w, sub, body).await.0
}

/// The route's status and the text of its body.
async fn answer(w: &World, sub: Option<&str>, body: serde_json::Value) -> (StatusCode, String) {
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
    let req = HttpRequest::builder()
        .method("PUT")
        .uri(format!("/v1/host-state-secrets/{PATH}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let text = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&text).into_owned())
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

/// `value` encrypted to the team's key and bound to `path` and `field`, as
/// the page sends it.
async fn encrypted(w: &World, path: &str, field: &str, value: &str) -> serde_json::Value {
    let key = w.writes.submission_key(&w.team).await.unwrap();
    let aad = submission_aad(SecretStoreKind::HostState, path, field);
    let sealed = seal(&key.public_key, &aad, value).unwrap();
    serde_json::json!({
        "key_id": key.key_id, "enc": sealed.enc, "ciphertext": sealed.ciphertext,
    })
}

/// The value stored at `PATH` under `private_key`.
async fn stored(w: &World) -> Option<String> {
    let at = host_state_secret_path(&w.team, PATH);
    let reader = AccessContext::system("test");
    let mut fields = w
        .secrets
        .read_secret(&at.effective_mount(), at.path(), &reader)
        .await
        .ok()?;
    fields.remove("private_key").map(|v| v.expose_owned())
}

#[tokio::test]
async fn an_encrypted_value_is_opened_and_stored() {
    let w = world(true);
    let sealed = encrypted(&w, PATH, "private_key", "Mk7-sealed").await;
    let body = serde_json::json!({ "sealed_fields": { "private_key": sealed } });
    assert_eq!(
        put_body(&w, Some("member"), body.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(stored(&w).await, None);
    assert_eq!(
        put_body(&w, Some("owner"), body).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(stored(&w).await.as_deref(), Some("Mk7-sealed"));
    assert_eq!(
        outcomes(&w.audit.rows().await),
        vec![
            ("member".into(), "host_state_secret_role".into()),
            ("owner".into(), "answered".into()),
        ]
    );
}

/// One that was made for another place, was changed, comes beside a readable
/// value or holds no field is refused, and what was stored stays.
#[tokio::test]
async fn an_encrypted_value_that_does_not_fit_stores_nothing() {
    let w = world(true);
    assert_eq!(
        put(&w, Some("owner"), "Mk7-first").await,
        StatusCode::NO_CONTENT
    );
    let good = encrypted(&w, PATH, "private_key", "Mk7-next").await;
    let elsewhere = encrypted(&w, "ssh/appliance-2", "private_key", "Mk7-next").await;
    let other_field = encrypted(&w, PATH, "password", "Mk7-next").await;
    let mut other_key = good.clone();
    other_key["key_id"] = "0000000000000000".into();
    let of = |sealed: &serde_json::Value| serde_json::json!({ "sealed_fields": { "private_key": sealed } });
    let bodies = [
        of(&elsewhere),
        of(&other_field),
        of(&other_key),
        of(&serde_json::json!("Mk7-next")),
        serde_json::json!({
            "fields": { "user": "Mk7-user" },
            "sealed_fields": { "private_key": good },
        }),
        serde_json::json!({ "sealed_fields": {} }),
        serde_json::json!({}),
    ];
    for body in &bodies {
        assert_eq!(
            put_body(&w, Some("owner"), body.clone()).await,
            StatusCode::BAD_REQUEST,
            "{body}"
        );
        assert_eq!(stored(&w).await.as_deref(), Some("Mk7-first"), "{body}");
    }
    let rows = outcomes(&w.audit.rows().await);
    assert_eq!(rows.len(), 1 + bodies.len());
    for (_, outcome) in &rows[1..] {
        assert_eq!(outcome, "bad_request");
    }
}

#[tokio::test]
async fn a_write_holds_a_limited_number_of_encrypted_values() {
    let w = world(true);
    let sealed = encrypted(&w, PATH, "private_key", "Mk7-sealed").await;
    let fields: serde_json::Map<_, _> =
        (0..33).map(|n| (format!("f{n}"), sealed.clone())).collect();
    let body = serde_json::json!({ "sealed_fields": fields });
    let (status, answer) = answer(&w, Some("owner"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(answer.contains("at most 32"), "{answer}");
}

/// The vault's fault is not the caller's.
#[tokio::test]
async fn an_encrypted_value_is_answered_503_when_the_key_cannot_be_read() {
    let w = world(true);
    let sealed = encrypted(&w, PATH, "private_key", "Mk7-sealed").await;
    let at = crate::application::secret_write_service::submission_key_path(&w.team);
    let broken = std::collections::HashMap::from([(
        "unknown".to_string(),
        crate::domain::secrets::SensitiveString::new("x"),
    )]);
    w.secrets
        .write_secret(
            &at.effective_mount(),
            at.path(),
            broken,
            &AccessContext::system("test"),
        )
        .await
        .unwrap();
    let body = serde_json::json!({ "sealed_fields": { "private_key": sealed } });
    assert_eq!(
        put_body(&w, Some("owner"), body).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(stored(&w).await, None);
    assert_eq!(
        outcomes(&w.audit.rows().await),
        vec![("owner".into(), "store_unavailable".into())]
    );
}

/// A body that could not be read is refused with what is expected, does not
/// come back in the answer and stores nothing.
#[tokio::test]
async fn a_body_that_could_not_be_read_is_not_repeated() {
    let w = world(true);
    for body in [
        serde_json::json!("Mk7-bare"),
        serde_json::json!({ "fields": "Mk7-bare" }),
        serde_json::json!({ "sealed_fields": "Mk7-bare" }),
    ] {
        let (status, text) = answer(&w, Some("owner"), body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(text.contains("fields"), "{text}");
        assert!(!text.contains("Mk7"), "{text}");
    }
    assert_eq!(stored(&w).await, None);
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

// ── aegis-architecture ITEM-400: a team's provider registrations ──────────
//
// DEC-159 c3 (CLAUSE-272): the reads of `/v1/provider-registrations` show a
// team's own registrations only to its owner and admins.

fn registration(name: &str) -> crate::domain::provider_registration::ProviderRegistrationSpec {
    serde_json::from_value(serde_json::json!({
        "name": name, "server": "github-ab12cd34",
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                    "read": "get_label", "create": "create_label" }],
    }))
    .unwrap()
}

/// The routes' state with a platform registration `platform-labels`, and
/// `own-labels` registered in each of `workspaces`.
async fn with_registrations(w: &World, workspaces: &[&TenantId]) -> EdgeApiState {
    use crate::application::provider_state_service::ProviderStateService;
    use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
    use crate::domain::provider_state::InMemoryProviderStateRepository;
    let service = ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
            registration("platform-labels"),
        ])),
    );
    for workspace in workspaces {
        service
            .save_provider(workspace, registration("own-labels"), "owner")
            .await
            .unwrap();
    }
    let mut state = w.state.clone();
    state.provider_states = Some(Arc::new(service));
    state
}

/// `GET uri` in `tenant` as `sub`: the status, the note and the body.
async fn read(
    state: &EdgeApiState,
    sub: Option<&str>,
    tenant: &TenantId,
    uri: &str,
) -> (StatusCode, Option<String>, serde_json::Value) {
    let identity = sub.map(consumer_identity);
    let tenant = tenant.clone();
    let app = router(state.clone()).layer(from_fn(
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
    let req = HttpRequest::builder().uri(uri).body(Body::empty()).unwrap();
    let answer = app.oneshot(req).await.unwrap();
    let status = answer.status();
    let note = answer
        .headers()
        .get("x-aegis-note")
        .map(|v| v.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(answer.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        note,
        serde_json::from_slice(&body).unwrap_or_default(),
    )
}

fn names(body: &serde_json::Value) -> Vec<&str> {
    body.as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_teams_registrations_are_read_only_by_its_owner_and_admins() {
    const LIST: &str = "/v1/provider-registrations";
    let w = world(true);
    let state = with_registrations(&w, &[&w.team]).await;
    let empty = with_registrations(&w, &[]).await;

    for manager in ["owner", "admin"] {
        let (status, note, body) = read(&state, Some(manager), &w.team, LIST).await;
        assert_eq!(status, StatusCode::OK, "{manager}: {body}");
        assert_eq!(note, None, "{manager}");
        let mut listed = names(&body);
        listed.sort_unstable();
        assert_eq!(listed, ["own-labels", "platform-labels"], "{manager}");
        let one = format!("{LIST}/own-labels");
        let (status, _, body) = read(&state, Some(manager), &w.team, &one).await;
        assert_eq!(status, StatusCode::OK, "{manager}: {body}");
    }

    for other in [Some("member"), None] {
        let (status, note, body) = read(&state, other, &w.team, LIST).await;
        assert_eq!(status, StatusCode::OK, "{other:?}: {body}");
        assert_eq!(names(&body), ["platform-labels"], "{other:?}");
        assert!(
            note.as_deref()
                .unwrap_or_default()
                .contains("only to its owners and admins"),
            "{other:?}: {note:?}"
        );
        // The same answer where the team has none.
        assert_eq!(
            read(&empty, other, &w.team, LIST).await.1,
            note,
            "{other:?}"
        );

        // The same refusal for a name that exists and one that does not.
        let there = read(&state, other, &w.team, &format!("{LIST}/own-labels")).await;
        let not_there = read(&state, other, &w.team, &format!("{LIST}/nothing")).await;
        assert_eq!(there.0, StatusCode::FORBIDDEN, "{other:?}");
        assert_eq!(not_there, there, "{other:?}");
        let platform = format!("{LIST}/platform-labels");
        let (status, _, _) = read(&state, other, &w.team, &platform).await;
        assert_eq!(status, StatusCode::OK, "{other:?}");
    }
}

/// A role that cannot be read is said to be that, not that the caller is no
/// owner.
#[tokio::test]
async fn a_teams_registrations_are_answered_503_when_the_role_cannot_be_read() {
    let w = world(true);
    let mut state = with_registrations(&w, &[&w.team]).await;
    state.teams = Some(Arc::new(
        crate::presentation::tenant_middleware::tests::UnreadableTeamRepo,
    ));
    for uri in [
        "/v1/provider-registrations",
        "/v1/provider-registrations/own-labels",
    ] {
        let (status, _, body) = read(&state, Some("owner"), &w.team, uri).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
        assert!(
            body.to_string().contains("could not be read"),
            "{uri}: {body}"
        );
    }
}

#[tokio::test]
async fn a_persons_own_workspace_still_reads_all_its_registrations() {
    let w = world(true);
    let own = TenantId::for_consumer_user("member").unwrap();
    let state = with_registrations(&w, &[&own]).await;
    let (status, note, body) =
        read(&state, Some("member"), &own, "/v1/provider-registrations").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(note, None);
    assert_eq!(names(&body).len(), 2, "{body}");
}
