// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GitRepoBindingRepository::count_by_owner` counts the repositories one
//! person has in one workspace (ADR-081 SD6): a repository's owner is the
//! owner of the volume it is kept on.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingRepository,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::PostgresGitRepoBindingRepository;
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

/// A repository of `owner`'s in `tenant`, stored on a volume of its own.
async fn stored_repository(pool: &PgPool, tenant: &TenantId, owner: &str, label: &str) {
    let volume = Volume::new(
        format!("git-{label}"),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: format!("/aegis/volumes/{label}").into(),
        },
        1024,
        VolumeOwnership::Persistent {
            owner: owner.to_string(),
        },
    )
    .unwrap();
    PostgresVolumeRepository::new(pool.clone())
        .save(&volume)
        .await
        .unwrap();
    let binding = GitRepoBinding::new(
        tenant.clone(),
        None,
        "https://example.com/acme/app.git".to_string(),
        GitRef::default(),
        None,
        volume.id,
        label.to_string(),
        CloneStrategy::Libgit2,
        false,
        None,
        None,
        None,
    );
    PostgresGitRepoBindingRepository::new(pool.clone())
        .save(&binding)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_persons_repositories_are_counted_in_one_workspace() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let team = tenant(&db.pool, "tenant-team").await;
    let other = tenant(&db.pool, "tenant-other").await;
    for (tenant, owner, label) in [
        (&team, "first-sub", "first-one"),
        (&team, "first-sub", "first-two"),
        (&team, "second-sub", "second-one"),
        (&other, "first-sub", "first-elsewhere"),
    ] {
        stored_repository(&db.pool, tenant, owner, label).await;
    }

    let repo = PostgresGitRepoBindingRepository::new(db.pool.clone());
    let mut counted = Vec::new();
    for (tenant, owner) in [
        (&team, "first-sub"),
        (&team, "second-sub"),
        (&team, "third-sub"),
        (&other, "first-sub"),
        (&other, "second-sub"),
    ] {
        counted.push(repo.count_by_owner(tenant, owner).await.unwrap());
    }
    assert_eq!(counted, [2, 1, 0, 1, 0]);
    db.drop().await;
}
