// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `CanvasSessionRepository::find_owned` and `find_by_owner` find one
//! person's canvas sessions in one workspace: a session's owner is the owner
//! of its workspace volume, also once that volume is deleted.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use aegis_orchestrator_core::domain::canvas::{
    CanvasSession, CanvasSessionId, CanvasSessionRepository, ConversationId, WorkspaceMode,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::PostgresCanvasSessionRepository;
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

/// A session of `owner`'s in `tenant`, on a volume of its own whose status is
/// `status`.
async fn stored_session(
    pool: &PgPool,
    tenant: &TenantId,
    owner: &str,
    name: &str,
    status: VolumeStatus,
    archived: bool,
) -> CanvasSessionId {
    let mut volume = Volume::new(
        format!("canvas-{name}"),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: format!("/aegis/volumes/{name}").into(),
        },
        1024,
        VolumeOwnership::persistent(owner),
    )
    .unwrap();
    volume.status = status;
    PostgresVolumeRepository::new(pool.clone())
        .save(&volume)
        .await
        .unwrap();
    let mut session = CanvasSession::new(
        tenant.clone(),
        ConversationId(uuid::Uuid::new_v4()),
        volume.id,
        WorkspaceMode::Ephemeral,
        None,
        Some(name.to_string()),
    )
    .unwrap();
    session.set_archived(archived);
    PostgresCanvasSessionRepository::new(pool.clone())
        .save(&session)
        .await
        .unwrap();
    session.id
}

#[tokio::test]
async fn a_persons_sessions_are_found_in_one_workspace() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let team = tenant(&db.pool, "tenant-team").await;
    let other = tenant(&db.pool, "tenant-other").await;
    let mut ids = Vec::new();
    for (tenant, owner, name, status, archived) in [
        (&team, "first-sub", "open", VolumeStatus::Available, false),
        (&team, "first-sub", "ended", VolumeStatus::Deleted, false),
        (
            &team,
            "first-sub",
            "put-away",
            VolumeStatus::Available,
            true,
        ),
        (
            &team,
            "second-sub",
            "theirs",
            VolumeStatus::Available,
            false,
        ),
        (
            &other,
            "first-sub",
            "elsewhere",
            VolumeStatus::Available,
            false,
        ),
    ] {
        ids.push(stored_session(&db.pool, tenant, owner, name, status, archived).await);
    }

    let repo = PostgresCanvasSessionRepository::new(db.pool.clone());
    let mut listed = Vec::new();
    for (tenant, owner, archived) in [
        (&team, "first-sub", false),
        (&team, "first-sub", true),
        (&team, "second-sub", true),
        (&team, "third-sub", true),
        (&other, "first-sub", true),
        (&other, "second-sub", true),
    ] {
        let mut names: Vec<String> = repo
            .find_by_owner(tenant, owner, archived)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|s| s.name)
            .collect();
        names.sort();
        listed.push(names.join(" "));
    }
    assert_eq!(
        listed,
        [
            "ended open",
            "ended open put-away",
            "theirs",
            "",
            "elsewhere",
            ""
        ]
    );

    let mut found = Vec::new();
    for id in &ids {
        found.push(
            repo.find_owned(id, &team, "first-sub")
                .await
                .unwrap()
                .is_some(),
        );
    }
    assert_eq!(found, [true, true, true, false, false]);
    db.drop().await;
}
