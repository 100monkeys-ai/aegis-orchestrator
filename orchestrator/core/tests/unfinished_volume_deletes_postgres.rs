// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The volume deletes that are not finished, counted
//!
//! How many volumes are in deletion and how long the oldest has been, read
//! from PostgreSQL and served as two metrics (zaru ITEM-2003).
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of `volumes.deleting_since` and of the two metrics

use std::time::Duration;

use aegis_orchestrator_core::application::unfinished_volume_deletes::report_unfinished_deletes;
use aegis_orchestrator_core::domain::repository::{UnfinishedDeletes, VolumeRepository};
use aegis_orchestrator_core::domain::volume::{
    StorageClass, TenantId, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const DAY: Duration = Duration::from_secs(86_400);

fn available(name: &str) -> Volume {
    let mut volume = Volume::new(
        name.to_string(),
        TenantId::default(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: format!("/aegis/volumes/local/{name}").into(),
        },
        1024,
        VolumeOwnership::persistent("user-2003"),
    )
    .unwrap();
    volume.mark_available().unwrap();
    volume
}

/// The value `metric` is served with.
fn served(handle: &PrometheusHandle, metric: &str) -> f64 {
    let scrape = handle.render();
    scrape
        .lines()
        .find_map(|line| line.strip_prefix(metric)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("{metric} is not in {scrape}"))
        .parse()
        .unwrap()
}

#[tokio::test]
async fn unfinished_deletes_are_counted_and_the_oldest_one_is_aged() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let volumes = PostgresVolumeRepository::new(db.pool.clone());
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);

    let (mut saved, in_sql, kept) = (available("saved"), available("in-sql"), available("kept"));
    for volume in [&saved, &in_sql, &kept] {
        volumes.save(volume).await.unwrap();
    }
    assert_eq!(
        volumes.unfinished_deletes().await.unwrap(),
        UnfinishedDeletes::default()
    );
    report_unfinished_deletes(&volumes).await;
    assert_eq!(served(&handle, "aegis_volumes_deleting"), 0.0);
    assert_eq!(
        served(&handle, "aegis_volumes_deleting_oldest_age_seconds"),
        0.0
    );

    // One goes to `deleting` by a save, one by another statement's own SQL.
    saved.mark_deleting().unwrap();
    volumes.save(&saved).await.unwrap();
    sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
        .bind(in_sql.id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    let dated: i64 =
        sqlx::query_scalar("SELECT count(*) FROM volumes WHERE deleting_since IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(dated, 2, "each delete has the time it was started");
    let unfinished = volumes.unfinished_deletes().await.unwrap();
    assert_eq!(unfinished.count, 2);
    assert!(unfinished.oldest < DAY, "{unfinished:?}");

    // Saved once more in deletion, a volume keeps the time.
    sqlx::query("UPDATE volumes SET deleting_since = now() - interval '2 days' WHERE id = $1")
        .bind(saved.id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    volumes.save(&saved).await.unwrap();
    report_unfinished_deletes(&volumes).await;
    assert_eq!(served(&handle, "aegis_volumes_deleting"), 2.0);
    let age = served(&handle, "aegis_volumes_deleting_oldest_age_seconds");
    let two_days = 2.0 * DAY.as_secs_f64();
    assert!((two_days..two_days + 3600.0).contains(&age), "{age}");

    // A finished delete is neither counted nor dated.
    saved.mark_deleted().unwrap();
    volumes.save(&saved).await.unwrap();
    let unfinished = volumes.unfinished_deletes().await.unwrap();
    assert_eq!(unfinished.count, 1);
    assert!(unfinished.oldest < DAY, "{unfinished:?}");
    db.drop().await;
}

/// A volume that was in deletion before the migration has no known start: it
/// is counted from the migration on, and not left out.
#[tokio::test]
async fn a_delete_older_than_the_column_is_aged_from_the_migration() {
    let Some(db) = TestDb::empty().await else {
        return;
    };
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");
    let mut migrations: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .collect();
    migrations.sort();
    let own = migrations
        .iter()
        .position(|p| p.to_string_lossy().ends_with("_volume_deleting_since.sql"))
        .expect("the migration that adds volumes.deleting_since");
    let volumes = PostgresVolumeRepository::new(db.pool.clone());
    let mut volume = available("before");
    volume.mark_deleting().unwrap();
    for (at, migration) in migrations.iter().enumerate() {
        if at == own {
            volumes.save(&volume).await.unwrap();
        }
        db.apply(&std::fs::read_to_string(migration).unwrap())
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", migration.display()));
    }

    let dated: bool =
        sqlx::query_scalar("SELECT deleting_since IS NOT NULL FROM volumes WHERE id = $1")
            .bind(volume.id.0)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(dated);
    assert_eq!(volumes.unfinished_deletes().await.unwrap().count, 1);
    db.drop().await;
}
