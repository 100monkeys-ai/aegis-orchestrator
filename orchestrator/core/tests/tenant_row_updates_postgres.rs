// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-056 tenant isolation, defence in depth (aegis-architecture
//! ITEM-476): a save of a volume, a git repository binding, a canvas session, a
//! credential binding, a script or a team updates the row of its id only
//! within the row's own tenant. A save under another tenant is refused with an
//! error and leaves the row, and what hangs on it, as it was. The tenant's own
//! second save still updates.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use aegis_orchestrator_core::domain::canvas::{
    CanvasSession, CanvasSessionRepository, ConversationId, WorkspaceMode,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialMetadata, CredentialProvider,
    CredentialScope, CredentialStatus, CredentialType, GrantTarget, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingRepository,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::script::{Script, ScriptRepository};
use aegis_orchestrator_core::domain::secrets::SecretPath;
use aegis_orchestrator_core::domain::team::{Team, TeamRepository};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PgTeamRepository, PostgresCanvasSessionRepository, PostgresCredentialBindingRepository,
    PostgresGitRepoBindingRepository, PostgresScriptRepository,
};
use sqlx::PgPool;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

async fn tenant(pool: &PgPool, slug: &str) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .unwrap();
    TenantId::from_string(slug).unwrap()
}

async fn tenants(pool: &PgPool) -> (TenantId, TenantId) {
    (
        tenant(pool, "tenant-owner").await,
        tenant(pool, "tenant-other").await,
    )
}

/// The tenant and the text column `column` of the row `id` of `table`.
async fn kept(pool: &PgPool, table: &str, column: &str, id: uuid::Uuid) -> (String, String) {
    sqlx::query_as(&format!(
        "SELECT tenant_id, {column}::text FROM {table} WHERE id = $1"
    ))
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A volume of `tenant`, stored.
async fn stored_volume(pool: &PgPool, tenant: &TenantId) -> Volume {
    let volume = Volume::new(
        "workspace".to_string(),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: "/aegis/volumes/owned".into(),
        },
        1024,
        VolumeOwnership::Persistent {
            owner: "owner-sub".to_string(),
        },
    )
    .unwrap();
    PostgresVolumeRepository::new(pool.clone())
        .save(&volume)
        .await
        .unwrap();
    volume
}

#[tokio::test]
async fn a_volume_is_updated_within_its_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let repo = PostgresVolumeRepository::new(db.pool.clone());
    let mut volume = stored_volume(&db.pool, &owner).await;

    let mut taken = volume.clone();
    taken.tenant_id = other;
    taken.size_limit_bytes = 4096;
    repo.save(&taken)
        .await
        .expect_err("a save under another tenant is refused");
    let row = kept(&db.pool, "volumes", "size_limit_bytes", volume.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "1024".to_string()));

    volume.size_limit_bytes = 2048;
    repo.save(&volume).await.expect("the tenant's own save");
    let row = kept(&db.pool, "volumes", "size_limit_bytes", volume.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "2048".to_string()));
    db.drop().await;
}

#[tokio::test]
async fn a_git_repository_binding_is_updated_within_its_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let volume = stored_volume(&db.pool, &owner).await;
    let repo = PostgresGitRepoBindingRepository::new(db.pool.clone());
    let mut binding = GitRepoBinding::new(
        owner,
        None,
        "https://example.com/acme/app.git".to_string(),
        GitRef::default(),
        None,
        volume.id,
        "owned".to_string(),
        CloneStrategy::Libgit2,
        false,
        None,
        None,
        None,
    );
    repo.save(&binding).await.unwrap();

    let mut taken = binding.clone();
    taken.tenant_id = other;
    taken.label = "taken".to_string();
    repo.save(&taken)
        .await
        .expect_err("a save under another tenant is refused");
    let row = kept(&db.pool, "git_repo_bindings", "label", binding.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "owned".to_string()));

    binding.label = "renamed".to_string();
    repo.save(&binding).await.expect("the tenant's own save");
    let row = kept(&db.pool, "git_repo_bindings", "label", binding.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "renamed".to_string()));

    // A ref nobody named is read back as that, and then as the branch the
    // first clone learned.
    let read = repo.find_by_id(&binding.id).await.unwrap().unwrap();
    assert_eq!(read.git_ref, GitRef::DefaultBranch {});
    assert_eq!(read.remote_default_branch, None);
    binding.keep_default_branch(Some("trunk".to_string()));
    repo.save(&binding).await.unwrap();
    let read = repo.find_by_id(&binding.id).await.unwrap().unwrap();
    assert_eq!(read.git_ref, GitRef::Branch("trunk".to_string()));
    assert_eq!(read.remote_default_branch.as_deref(), Some("trunk"));
    db.drop().await;
}

#[tokio::test]
async fn a_canvas_session_is_updated_within_its_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let volume = stored_volume(&db.pool, &owner).await;
    let repo = PostgresCanvasSessionRepository::new(db.pool.clone());
    let mut session = CanvasSession::new(
        owner,
        ConversationId(uuid::Uuid::new_v4()),
        volume.id,
        WorkspaceMode::Ephemeral,
        None,
        Some("owned".to_string()),
    )
    .unwrap();
    repo.save(&session).await.unwrap();

    let mut taken = session.clone();
    taken.tenant_id = other;
    taken.name = Some("taken".to_string());
    repo.save(&taken)
        .await
        .expect_err("a save under another tenant is refused");
    let row = kept(&db.pool, "canvas_sessions", "name", session.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "owned".to_string()));

    session.name = Some("renamed".to_string());
    repo.save(&session).await.expect("the tenant's own save");
    let row = kept(&db.pool, "canvas_sessions", "name", session.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "renamed".to_string()));
    db.drop().await;
}

#[tokio::test]
async fn a_credential_binding_and_its_grants_are_updated_within_its_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let id = CredentialBindingId::new();
    let now = chrono::Utc::now();
    let mut binding = UserCredentialBinding {
        id,
        owner_user_id: "owner-sub".to_string(),
        tenant_id: owner.clone(),
        credential_type: CredentialType::Secret,
        provider: CredentialProvider::new("gitlab"),
        secret_path: SecretPath::for_tenant(owner, "kv", format!("c/{}", id.0)),
        scope: CredentialScope::Personal,
        status: CredentialStatus::Active,
        metadata: CredentialMetadata {
            label: "owned".to_string(),
            tags: None,
            service_url: None,
            external_account_id: None,
            oauth_scopes: None,
            mailbox: None,
            reach: None,
            calendar: None,
            credential_template: None,
            secret_replaced_at: None,
            app: None,
        },
        grants: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    binding.add_grant(GrantTarget::AllAgents, "owner-sub".to_string());
    repo.save(&binding).await.unwrap();

    let grants = || {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM credential_grants WHERE binding_id = $1")
            .bind(id.0)
            .fetch_one(&db.pool)
    };
    let mut taken = binding.clone();
    taken.tenant_id = other;
    taken.metadata.label = "taken".to_string();
    taken.grants.clear();
    repo.save(&taken)
        .await
        .expect_err("a save under another tenant is refused");
    let row = kept(&db.pool, "credential_bindings", "label", id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "owned".to_string()));
    assert_eq!(grants().await.unwrap(), 1, "its grants are left too");

    binding.metadata.label = "renamed".to_string();
    binding.grants.clear();
    repo.save(&binding).await.expect("the tenant's own save");
    let row = kept(&db.pool, "credential_bindings", "label", id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "renamed".to_string()));
    assert_eq!(grants().await.unwrap(), 0);
    db.drop().await;
}

#[tokio::test]
async fn a_script_and_its_versions_are_updated_within_its_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let repo = PostgresScriptRepository::new(db.pool.clone());
    let mut script = Script::new(
        owner,
        "owner-sub".to_string(),
        "owned".to_string(),
        "the owner's".to_string(),
        "console.log(1)".to_string(),
        Vec::new(),
    )
    .unwrap();
    repo.save(&script).await.unwrap();

    let id = script.id.0;
    let versions = || {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM script_versions WHERE script_id = $1")
            .bind(id)
            .fetch_one(&db.pool)
    };
    let mut taken = script.clone();
    taken.tenant_id = other;
    taken.description = "taken".to_string();
    taken.version = 2;
    repo.save(&taken)
        .await
        .expect_err("a save under another tenant is refused");
    let row = kept(&db.pool, "scripts", "description", script.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "the owner's".to_string()));
    assert_eq!(versions().await.unwrap(), 1, "no version is added");

    script.description = "changed".to_string();
    script.version = 2;
    repo.save(&script).await.expect("the tenant's own save");
    let row = kept(&db.pool, "scripts", "description", script.id.0).await;
    assert_eq!(row, ("tenant-owner".to_string(), "changed".to_string()));
    db.drop().await;
}

#[tokio::test]
async fn a_team_is_updated_within_its_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (_, other) = tenants(&db.pool).await;
    let repo = PgTeamRepository::new(db.pool.clone());
    let mut team = Team::provision(
        "owned".to_string(),
        "owner-sub".to_string(),
        TenantTier::Business,
    )
    .unwrap();
    let own = tenant(&db.pool, team.tenant_id.as_str()).await;
    repo.save(&team).await.unwrap();

    let mut taken = team.clone();
    taken.tenant_id = other;
    taken.display_name = "taken".to_string();
    repo.save(&taken)
        .await
        .expect_err("a save under another tenant is refused");
    let row = kept(&db.pool, "teams", "display_name", team.id.0).await;
    assert_eq!(row, (own.as_str().to_string(), "owned".to_string()));

    team.display_name = "renamed".to_string();
    repo.save(&team).await.expect("the tenant's own save");
    let row = kept(&db.pool, "teams", "display_name", team.id.0).await;
    assert_eq!(row, (own.as_str().to_string(), "renamed".to_string()));
    db.drop().await;
}
