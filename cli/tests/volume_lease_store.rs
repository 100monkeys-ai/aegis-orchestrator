// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Volume leases against a real PostgreSQL through PgBouncer in transaction
//! mode (AEGIS ADR-036 Updates, storage step 3a; migration 087).
//!
//! One writer per volume across the cluster: of two holders contending only
//! one wins; renewal is judged by the database clock and keeps the epoch; a
//! superseded epoch is fenced, for a flush and for a release; a volume's
//! lease goes with the volume. Without `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL` the database tests do nothing and say so; in
//! CI they fail instead.

use aegis_orchestrator::daemon::migrations::{apply_migrations, MIGRATOR};
use aegis_orchestrator_core::domain::volume::VolumeId;
use aegis_orchestrator_core::domain::volume_lease::{
    LeaseEpoch, LeaseGrant, LeaseHolder, VolumeLeaseRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume_lease::{
    PgVolumeLeaseRepository, ACQUIRE_LEASE_SQL, DRAINED_SINCE_SQL, ENSURE_LEASE_SQL,
    GIVE_UP_LEASE_SQL, HELD_BEFORE_SQL, HOLDS_LEASE_SQL, LEFT_BY_EARLIER_STARTS_SQL,
    RELEASE_LEASE_SQL, WANT_LEASE_SQL,
};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::time::Duration;

/// The UPDATE or DELETE statements of `sql` that carry no WHERE clause, as
/// cluster_duties.rs reads them.
fn unbounded_writes(sql: &str) -> Vec<String> {
    let code: String = sql
        .lines()
        .map(|l| l.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    code.split(';')
        .map(|s| s.split_whitespace().collect::<Vec<_>>())
        .filter(|w| matches!(w.first(), Some(&"update") | Some(&"delete")))
        .filter(|w| !w.contains(&"where"))
        .map(|w| w.join(" "))
        .collect()
}

#[test]
fn every_lease_statement_and_migrations_087_and_102_pass_pg_strict() {
    let migration = |version| {
        MIGRATOR
            .iter()
            .find(|m| m.version == version)
            .unwrap_or_else(|| panic!("migration {version} ships"))
            .sql
            .as_ref()
    };
    for sql in [
        ENSURE_LEASE_SQL,
        ACQUIRE_LEASE_SQL,
        RELEASE_LEASE_SQL,
        GIVE_UP_LEASE_SQL,
        LEFT_BY_EARLIER_STARTS_SQL,
        HELD_BEFORE_SQL,
        HOLDS_LEASE_SQL,
        WANT_LEASE_SQL,
        DRAINED_SINCE_SQL,
        migration(87),
        migration(102),
    ] {
        assert!(unbounded_writes(sql).is_empty(), "{sql}");
    }
}

fn url(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("{name} is not set; in CI these tests must reach PostgreSQL through PgBouncer")
        }
        _ => {
            eprintln!("skipped: {name} is not set");
            None
        }
    }
}

struct Db {
    pool: PgPool,
    server: PgPool,
    name: String,
}

impl Db {
    async fn new() -> Option<Self> {
        let postgres = url("AEGIS_TEST_POSTGRES_URL")?;
        let bouncer = url("AEGIS_TEST_PGBOUNCER_URL")?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&postgres)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_volume_lease_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options = bouncer
            .parse::<PgConnectOptions>()
            .expect("the PgBouncer URL parses")
            .database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect through PgBouncer");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { pool, server, name })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

async fn a_volume(pool: &PgPool) -> VolumeId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ('u-test', 'test', 'test', 'test') ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .expect("a tenant");
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO volumes (id, name, tenant_id, storage_class, backend, size_limit_bytes, \
         status, ownership) VALUES ($1, 'binding', 'u-test', '{}', '{}', 1000, '\"Available\"', '{}')",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("a volume");
    VolumeId(id)
}

fn holder(n: u128, incarnation: i64) -> LeaseHolder {
    LeaseHolder {
        node_id: uuid::Uuid::from_u128(n),
        incarnation,
    }
}

const TTL: Duration = Duration::from_secs(30);

fn epoch_of(grant: Option<LeaseGrant>) -> Option<LeaseEpoch> {
    grant.map(|g| g.epoch)
}

#[tokio::test]
async fn two_holders_contending_only_one_wins() {
    let Some(db) = Db::new().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume = a_volume(&pool).await;
    let leases = PgVolumeLeaseRepository::new(pool.clone());
    let (a, b) = (holder(1, 1), holder(2, 1));

    let (first, second) = tokio::join!(
        leases.acquire(volume, a, TTL, false),
        leases.acquire(volume, b, TTL, false)
    );
    let (first, second) = (epoch_of(first.unwrap()), epoch_of(second.unwrap()));
    assert!(
        first.is_some() != second.is_some(),
        "exactly one of two contenders holds it: {first:?} {second:?}"
    );
    let (winner, loser, epoch) = match (first, second) {
        (Some(epoch), None) => (a, b, epoch),
        (None, Some(epoch)) => (b, a, epoch),
        _ => unreachable!(),
    };
    assert_eq!(
        leases.acquire(volume, loser, TTL, false).await.unwrap(),
        None
    );
    assert_eq!(
        epoch_of(leases.acquire(volume, winner, TTL, false).await.unwrap()),
        Some(epoch),
        "a renewal keeps the epoch"
    );
    assert!(leases.holds(volume, winner, epoch).await.unwrap());
    assert!(!leases.holds(volume, loser, epoch).await.unwrap());

    // A newer incarnation of the winner's node takes over at once.
    let restarted = holder(winner.node_id.as_u128(), 2);
    let taken = leases
        .acquire(volume, restarted, TTL, false)
        .await
        .unwrap()
        .unwrap();
    assert!(taken.epoch > epoch);
    assert!(!leases.holds(volume, winner, epoch).await.unwrap());
    db.drop().await;
}

#[tokio::test]
async fn the_lease_runs_out_by_the_database_clock_and_the_old_epoch_is_fenced() {
    let Some(db) = Db::new().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume = a_volume(&pool).await;
    let leases = PgVolumeLeaseRepository::new(pool.clone());
    let (a, b) = (holder(1, 1), holder(2, 1));
    let short = Duration::from_millis(1500);

    let epoch = leases
        .acquire(volume, a, short, false)
        .await
        .unwrap()
        .unwrap()
        .epoch;
    // Renewed before it runs out, it stays a's at the same epoch, past the
    // end of the first grant.
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(
            epoch_of(leases.acquire(volume, a, short, false).await.unwrap()),
            Some(epoch)
        );
        assert_eq!(leases.acquire(volume, b, short, false).await.unwrap(), None);
    }

    // Not renewed, it runs out and b takes it at a new epoch.
    tokio::time::sleep(short + Duration::from_millis(300)).await;
    assert!(!leases.holds(volume, a, epoch).await.unwrap(), "expired");
    let taken = leases
        .acquire(volume, b, TTL, false)
        .await
        .unwrap()
        .unwrap()
        .epoch;
    assert!(taken > epoch);

    // The old epoch is fenced: no flush under it, and no release of b's.
    assert!(!leases.holds(volume, a, epoch).await.unwrap());
    assert!(!leases.release(volume, a, epoch).await.unwrap());
    assert!(leases.holds(volume, b, taken).await.unwrap());

    // b gives it up; a takes it again, at yet another epoch.
    assert!(leases.release(volume, b, taken).await.unwrap());
    let again = leases
        .acquire(volume, a, TTL, false)
        .await
        .unwrap()
        .unwrap()
        .epoch;
    assert!(again > taken);
    db.drop().await;
}

#[tokio::test]
async fn a_volumes_lease_goes_with_the_volume() {
    let Some(db) = Db::new().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume = a_volume(&pool).await;
    let leases = PgVolumeLeaseRepository::new(pool.clone());
    leases
        .acquire(volume, holder(1, 1), TTL, false)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("DELETE FROM volumes WHERE id = $1")
        .bind(volume.0)
        .execute(&pool)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM volume_leases WHERE volume_id = $1")
        .bind(volume.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.drop().await;
}

/// Storage step 4: a host that does not hold the volume asks for a drain;
/// the holder learns of it on its next renewal, and the asking host waits
/// for a drain stamped at or after its asking, or for no live holder.
#[tokio::test]
async fn a_drain_is_asked_for_seen_by_the_holder_and_waited_on() {
    let Some(db) = Db::new().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume = a_volume(&pool).await;
    let leases = PgVolumeLeaseRepository::new(pool.clone());
    let (a, b) = (holder(1, 1), holder(2, 1));

    let held = leases
        .acquire(volume, a, TTL, false)
        .await
        .unwrap()
        .unwrap();
    assert!(!held.wanted, "nobody has asked yet");

    // b cannot hold it, so b asks for a drain.
    assert_eq!(leases.acquire(volume, b, TTL, false).await.unwrap(), None);
    let asked = leases.want(volume, TTL).await.unwrap();
    assert!(
        !leases.drained_since(volume, asked).await.unwrap(),
        "a holds it and has not drained since b asked"
    );

    // a's renewal says so, at the same epoch; a renewal that is not yet
    // drained stamps nothing.
    let renewed = leases
        .acquire(volume, a, TTL, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        renewed,
        LeaseGrant {
            epoch: held.epoch,
            wanted: true
        }
    );
    assert!(!leases.drained_since(volume, asked).await.unwrap());

    // a drains and says so on its next renewal: b may read.
    leases.acquire(volume, a, TTL, true).await.unwrap().unwrap();
    assert!(leases.drained_since(volume, asked).await.unwrap());

    // A later ask waits for a later drain.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let later = leases.want(volume, TTL).await.unwrap();
    assert!(later > asked);
    assert!(!leases.drained_since(volume, later).await.unwrap());
    leases.acquire(volume, a, TTL, true).await.unwrap().unwrap();
    assert!(leases.drained_since(volume, later).await.unwrap());

    // The ask runs out: a may queue again.
    let short = Duration::from_millis(300);
    sqlx::query("UPDATE volume_leases SET wanted_until = now() + make_interval(secs => $2) WHERE volume_id = $1")
        .bind(volume.0)
        .bind(short.as_secs_f64())
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(short + Duration::from_millis(200)).await;
    let free = leases
        .acquire(volume, a, TTL, false)
        .await
        .unwrap()
        .unwrap();
    assert!(!free.wanted, "the ask ran out");

    // A change of holder clears the ask: it was asked of the old holder.
    let asked_of_a = leases.want(volume, TTL).await.unwrap();
    assert!(leases.release(volume, a, held.epoch).await.unwrap());
    assert!(leases.drained_since(volume, asked_of_a).await.unwrap());
    let b_holds = leases
        .acquire(volume, b, TTL, false)
        .await
        .unwrap()
        .unwrap();
    assert!(!b_holds.wanted, "b is not asked to drain for a's sake");
    assert!(leases.release(volume, b, b_holds.epoch).await.unwrap());
    let held = leases
        .acquire(volume, a, TTL, false)
        .await
        .unwrap()
        .unwrap();

    // With no live holder, everything is in storage already.
    assert!(leases.release(volume, a, held.epoch).await.unwrap());
    let unheld = leases.want(volume, TTL).await.unwrap();
    assert!(leases.drained_since(volume, unheld).await.unwrap());
    db.drop().await;
}

/// A stopping process gives a lease up: it cannot take it again, anybody
/// else can at once, and a later start of its node can tell this from a
/// process that died.
#[tokio::test]
async fn a_lease_given_up_is_told_from_one_a_dead_process_left() {
    let Some(db) = Db::new().await else {
        return;
    };
    let pool = db.pool.clone();
    let leases = PgVolumeLeaseRepository::new(pool.clone());
    let (given_up, left) = (a_volume(&pool).await, a_volume(&pool).await);
    let (first, second) = (holder(1, 1), holder(1, 2));

    assert!(!leases.held_before(given_up, second).await.unwrap());
    for volume in [given_up, left] {
        let held = leases.acquire(volume, first, TTL, false).await.unwrap();
        assert!(held.is_some());
        assert!(!leases.held_before(volume, first).await.unwrap());
        assert!(leases.held_before(volume, second).await.unwrap());
    }
    assert!(!leases.give_up(given_up, second).await.unwrap());
    assert!(leases.give_up(given_up, first).await.unwrap());

    let again = leases.acquire(given_up, first, TTL, false).await.unwrap();
    assert_eq!(again, None, "it was given up for good");
    let asked = leases.want(given_up, TTL).await.unwrap();
    assert!(leases.drained_since(given_up, asked).await.unwrap());

    let mut found = leases.left_by_earlier_starts(second).await.unwrap();
    found.sort_by_key(|(_, given_up)| *given_up);
    assert_eq!(found, [(left, false), (given_up, true)]);
    assert!(leases
        .left_by_earlier_starts(first)
        .await
        .unwrap()
        .is_empty());

    let other = leases.acquire(given_up, holder(2, 1), TTL, false).await;
    assert!(other.unwrap().is_some(), "another node takes it at once");
    db.drop().await;
}

/// Asking for a drain of a volume no host has ever held creates its row and
/// answers at once.
#[tokio::test]
async fn a_drain_of_a_volume_never_held_is_answered_at_once() {
    let Some(db) = Db::new().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume = a_volume(&pool).await;
    let leases = PgVolumeLeaseRepository::new(pool.clone());
    let asked = leases.want(volume, TTL).await.unwrap();
    assert!(leases.drained_since(volume, asked).await.unwrap());
    db.drop().await;
}
