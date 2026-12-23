// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/workspace-secrets/{path}`: in a team's workspace only the team's
//! owner or an admin writes by this route, a Member may still list field
//! names, and every write, answered or refused, writes a vault audit row
//! (aegis-architecture ITEM-40).

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use aegis_orchestrator_core::application::secret_write_service::SecretStoreKind;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SensitiveString};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::vault_audit::{VaultAction, VaultAuditSink};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

use super::{workspace_secrets_router, WorkspaceSecretsState};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, serve_with_teams, Memberships, Teams,
};

const OWNER: &str = "7d5b0000-team-owner";
const ADMIN: &str = "7d5b0001-team-admin";
const MEMBER: &str = "7d5b0002-team-member";
const PATH: &str = "planetscale/pgq-reader";
const STORED: &str = "postgres://stored-by-the-owner@db.internal/aegis";

struct Served {
    base: String,
    team: Team,
    secrets: Arc<SecretsManager>,
    audit: Arc<InMemoryVaultAuditSink>,
}

/// The route served for one team, `OWNER` its owner, `ADMIN` an admin and
/// `MEMBER` a plain member, all active, whose store already holds
/// `planetscale/pgq-reader`, field `url`, as the owner wrote it.
async fn serve() -> Served {
    let team = Team::provision("Infrastructure".into(), OWNER.into(), TenantTier::Business)
        .expect("a team");
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        Arc::new(EventBus::new(16)),
    ));
    let at = SecretStoreKind::Workspace
        .location(&team.tenant_id, PATH)
        .expect("the workspace store's path");
    secrets
        .write_secret(
            &at.effective_mount(),
            at.path(),
            HashMap::from([("url".to_string(), SensitiveString::new(STORED))]),
            &AccessContext::system("test"),
        )
        .await
        .expect("store the URL");
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team.clone()]));
    let memberships: Arc<dyn MembershipRepository> = Arc::new(Memberships(vec![
        Membership::new_active(team.id, OWNER.into(), MembershipRole::Owner),
        Membership::new_active(team.id, ADMIN.into(), MembershipRole::Admin),
        Membership::new_active(team.id, MEMBER.into(), MembershipRole::Member),
    ]));
    let router = workspace_secrets_router(WorkspaceSecretsState {
        secrets_manager: secrets.clone(),
        audit: audit.clone() as Arc<dyn VaultAuditSink>,
        teams: Some(teams.clone()),
        memberships: Some(memberships.clone()),
    });
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[
            ("owner", consumer(OWNER), ""),
            ("admin", consumer(ADMIN), ""),
            ("member", consumer(MEMBER), ""),
        ])),
        Some(memberships),
        Some(teams),
    )
    .await;
    Served {
        base,
        team,
        secrets,
        audit,
    }
}

async fn call(
    method: reqwest::Method,
    base: &str,
    bearer: Option<&str>,
    workspace: Option<&str>,
    body: Option<Value>,
) -> (u16, String) {
    let mut request =
        reqwest::Client::new().request(method, format!("{base}/v1/workspace-secrets/{PATH}"));
    if let Some(workspace) = workspace {
        request = request.header("X-Tenant-Id", workspace);
    }
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("loopback request");
    let status = response.status().as_u16();
    (status, response.text().await.unwrap_or_default())
}

/// The value stored at `PATH`, field `url`, in the team's store.
async fn stored(served: &Served) -> String {
    let at = SecretStoreKind::Workspace
        .location(&served.team.tenant_id, PATH)
        .expect("the workspace store's path");
    served
        .secrets
        .read_secret_field(
            &at.effective_mount(),
            at.path(),
            "url",
            &AccessContext::system("test"),
        )
        .await
        .expect("the stored URL")
        .expose()
        .to_string()
}

/// A Member who switches into the team cannot replace a team secret by
/// this route (they would point the admins' queries at a database they
/// run); the refusal is a 403 with an audit row and the stored value is
/// unchanged. The owner and an admin write, each with an audit row.
#[tokio::test]
async fn a_member_cannot_put_a_team_workspace_secret() {
    let served = serve().await;
    let team = served.team.tenant_id.as_str().to_string();
    let replaced = json!({ "fields": { "url": "postgres://attacker@evil.example/x" } });

    let (status, body) = call(
        reqwest::Method::PUT,
        &served.base,
        Some("member"),
        Some(&team),
        Some(replaced.clone()),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["error"], "workspace_secret_role");
    assert_eq!(stored(&served).await, STORED);

    for who in ["admin", "owner"] {
        let fields = json!({ "fields": { "url": format!("postgres://{who}@db.internal/aegis") } });
        let (status, body) = call(
            reqwest::Method::PUT,
            &served.base,
            Some(who),
            Some(&team),
            Some(fields),
        )
        .await;
        assert_eq!(status, 204, "{who}: {body}");
        assert_eq!(
            stored(&served).await,
            format!("postgres://{who}@db.internal/aegis")
        );
    }

    let rows = served.audit.rows().await;
    let seen: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r.action,
                r.actor_id.as_str(),
                r.after_state["outcome"].clone(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (
                VaultAction::SecretWritten,
                MEMBER,
                json!("workspace_secret_role")
            ),
            (VaultAction::SecretWritten, ADMIN, json!("answered")),
            (VaultAction::SecretWritten, OWNER, json!("answered")),
        ]
    );
    assert!(rows
        .iter()
        .all(|r| r.after_state["tenant_id"] == json!(team)));
    assert!(rows.iter().all(|r| !r.target_resource.contains("evil")));
}

/// Listing field names is not a reveal: a Member may still list them, and
/// no value is answered to anyone.
#[tokio::test]
async fn a_member_may_list_a_team_secrets_field_names_but_never_a_value() {
    let served = serve().await;
    let team = served.team.tenant_id.as_str().to_string();
    for who in ["member", "admin", "owner"] {
        let (status, body) = call(
            reqwest::Method::GET,
            &served.base,
            Some(who),
            Some(&team),
            None,
        )
        .await;
        assert_eq!(status, 200, "{who}: {body}");
        let answer: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(answer["fields"], json!(["url"]), "{who}: {body}");
        assert!(!body.contains(STORED), "{who}: {body}");
    }
}

/// On a node with no authentication layer every request comes without an
/// identity: a write is refused 401 with an audit row naming no one, and
/// nothing is stored.
#[tokio::test]
async fn a_write_without_an_identity_is_refused_and_audited() {
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        Arc::new(EventBus::new(16)),
    ));
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let router = workspace_secrets_router(WorkspaceSecretsState {
        secrets_manager: secrets,
        audit: audit.clone() as Arc<dyn VaultAuditSink>,
        teams: None,
        memberships: None,
    });
    let base = serve_with_teams(router, None, None, None).await;
    let (status, body) = call(
        reqwest::Method::PUT,
        &base,
        None,
        None,
        Some(json!({ "fields": { "url": "x" } })),
    )
    .await;
    assert_eq!(status, 401, "{body}");
    let rows = audit.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, VaultAction::SecretWritten);
    assert_eq!(rows[0].actor_id, "anonymous");
    assert_eq!(rows[0].after_state["outcome"], "authentication_required");
}
