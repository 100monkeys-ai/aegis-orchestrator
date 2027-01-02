// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The room servers have for workflow steps, against a real PostgreSQL
//! through PgBouncer in transaction mode (AEGIS ADR-152, Update
//! `steps-by-size-2026-12-23`; migration 128; zaru ITEM-1939).
//!
//! Two steps are never given the same room, whichever members ask; a small
//! server is never given a large step; and what a run took is free again when
//! the step gives it back, or when the run has ended without doing so.
//! Without `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL` the
//! database tests do nothing and say so; in CI they fail instead.

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator::daemon::migrations::{apply_migrations, MIGRATOR};
use aegis_orchestrator::daemon::server::connect_postgres_as_it_is;
use aegis_orchestrator_core::application::step_room::{DeclaredStates, NoRoomForBuild, StepRooms};
use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::cluster_membership::{NodeJoin, NodeLeaseRepository};
use aegis_orchestrator_core::domain::node_config::{DatabaseConfig, NodeConfigManifest};
use aegis_orchestrator_core::domain::step_room::{
    Choice, Room, ShortOfDisk, StepAsk, StepRoomRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::WorkflowState;
use aegis_orchestrator_core::infrastructure::cluster::overview::PgClusterOverview;
use aegis_orchestrator_core::infrastructure::cluster::step_room_repo::{
    PgStepRoomRepository, SHORT_OF_DISK_SQL, STATEMENTS,
};
use aegis_orchestrator_core::infrastructure::cluster::PgNodeLeaseRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

const TENANT: &str = "u-1";
/// The workspace of another customer.
const OTHER: &str = "u-2";

/// The UPDATE or DELETE statements of `sql` that carry no WHERE clause.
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
fn every_step_room_statement_and_migration_passes_pg_strict() {
    let migration = |version: i64| -> &'static str {
        MIGRATOR
            .iter()
            .find(|m| m.version == version)
            .expect("the migration ships")
            .sql
            .as_ref()
    };
    for (name, sql) in STATEMENTS.into_iter().chain([
        ("migration 128", migration(128)),
        ("migration 146", migration(146)),
        ("migration 196", migration(196)),
        ("migration 204", migration(204)),
        ("migration 210", migration(210)),
    ]) {
        assert!(unbounded_writes(sql).is_empty(), "{name}: {sql}");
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
        let name = format!("aegis_step_room_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options = bouncer
            .parse::<PgConnectOptions>()
            .expect("the PgBouncer URL parses")
            .database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(8)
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
            .unwrap();
    }

    fn rooms(&self) -> PgStepRoomRepository {
        PgStepRoomRepository::new(self.pool.clone(), None)
    }

    /// A live member; it lends `lends`, or has not said what it lends.
    async fn member(&self, lends: Option<Room>) -> NodeId {
        let node_id = NodeId::new();
        sqlx::query(
            "INSERT INTO registered_nodes (node_id, role, registry_status) \
             VALUES ($1, 'hybrid', 'active')",
        )
        .bind(node_id.0)
        .execute(&self.pool)
        .await
        .unwrap();
        PgNodeLeaseRepository::new(self.pool.clone())
            .join(&NodeJoin {
                node_id,
                role: "hybrid".to_string(),
                public_key: vec![9; 32],
                grpc_address: format!("10.201.0.{}:50056", (node_id.0.as_u128() % 200) + 20),
                vrack_address: None,
                lease_ttl: Duration::from_secs(60),
                max_executions: None,
                display_name: None,
            })
            .await
            .unwrap();
        if let Some(room) = lends {
            self.rooms().lend(node_id, room).await.unwrap();
        }
        node_id
    }

    /// A running run of [`TENANT`], with no workflow of its own.
    async fn run(&self) -> Uuid {
        self.run_of(TENANT).await
    }

    /// The workspace of a new team that the person `owner` owns.
    async fn team(&self, owner: &str) -> String {
        let id = Uuid::new_v4();
        let tenant = format!("t-{id}");
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
             VALUES ($1, $2, 'Team', $3, 'business', $2)",
        )
        .bind(id)
        .bind(&tenant)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        tenant
    }

    /// `state` of `run` has waited for `minutes`.
    async fn waited(&self, run: Uuid, state: &str, minutes: i32) {
        sqlx::query(
            "UPDATE step_room SET asked_at = now() - make_interval(mins => $3) \
             WHERE execution_id = $1 AND state_name = $2",
        )
        .bind(run)
        .bind(state)
        .bind(minutes)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// A running run of `tenant`.
    async fn run_of(&self, tenant: &str) -> Uuid {
        let id = Uuid::new_v4();
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, status, security_context_name) \
             VALUES ($1, $2, $3, 'w', 'r', 'running', 'zaru-free')",
        )
        .bind(id)
        .bind(tenant)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    }
}

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn gib(memory: u64, cpus: u64) -> Room {
    Room {
        cpu_millis: cpus * 1_000,
        memory_bytes: memory * 1_073_741_824,
    }
}

fn ask(run: Uuid, state: &str, room: Room) -> StepAsk {
    StepAsk {
        tenant_id: tenant(),
        run,
        state: state.to_string(),
        room,
        only: None,
    }
}

fn ask_of(tenant: &str, run: Uuid, state: &str, room: Room) -> StepAsk {
    StepAsk {
        tenant_id: TenantId::new(tenant).unwrap(),
        ..ask(run, state, room)
    }
}

/// Whether `ask` finds no room for it now.
async fn waits(rooms: &PgStepRoomRepository, ask: &StepAsk) -> bool {
    matches!(rooms.take(ask).await.unwrap().choice, Choice::Full { .. })
}

#[tokio::test]
async fn freed_room_goes_to_the_customer_that_holds_the_least_however_many_runs_wait() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let busy = db.run().await;
    for state in ["A", "B", "C", "D"] {
        let taken = rooms.take(&ask(busy, state, gib(2, 1))).await.unwrap();
        assert_eq!(
            taken.choice,
            Choice::On(only),
            "one customer may use it all"
        );
    }
    let mut more = Vec::new();
    for _ in 0..3 {
        let next = ask(db.run().await, "TEST", gib(2, 1));
        assert!(waits(&rooms, &next).await);
        more.push(next);
    }
    let other = ask_of(OTHER, db.run_of(OTHER).await, "TEST", gib(2, 1));
    assert!(waits(&rooms, &other).await);

    rooms.give_back(&tenant(), busy, "A").await.unwrap();
    for next in &more {
        assert!(
            waits(&rooms, next).await,
            "the room is the other customer's"
        );
    }
    assert_eq!(rooms.take(&other).await.unwrap().choice, Choice::On(only));

    rooms.give_back(&tenant(), busy, "B").await.unwrap();
    assert!(
        waits(&rooms, &more[1]).await,
        "within a customer the oldest"
    );
    assert_eq!(rooms.take(&more[0]).await.unwrap().choice, Choice::On(only));
    db.drop().await;
}

/// aegis-architecture ITEM-362: the largest server has the most room of all,
/// and every step sent there fails while its container engine is lost.
#[tokio::test]
async fn a_server_that_cannot_run_a_container_is_given_no_step_until_it_can() {
    let Some(db) = Db::new().await else { return };
    let large = db.member(Some(gib(16, 8))).await;
    let small = db.member(Some(gib(4, 2))).await;
    let rooms = db.rooms();
    rooms.takes_steps(large, false).await.unwrap();

    let fits_both = ask(db.run().await, "TEST", gib(2, 1));
    let taken = rooms.take(&fits_both).await.unwrap();
    assert_eq!(taken.choice, Choice::On(small));
    let fits_large = ask(db.run().await, "TEST", gib(8, 4));
    assert!(
        waits(&rooms, &fits_large).await,
        "it waits for the server to come back, and is not refused"
    );

    rooms.takes_steps(large, true).await.unwrap();
    let taken = rooms.take(&fits_large).await.unwrap();
    assert_eq!(taken.choice, Choice::On(large));

    // A core that starts again says anew what its server lends.
    rooms.takes_steps(small, false).await.unwrap();
    rooms.lend(small, gib(4, 2)).await.unwrap();
    let servers = rooms.servers().await.unwrap();
    assert!(servers.members.iter().all(|m| m.takes_steps));
    db.drop().await;
}

#[tokio::test]
async fn a_small_run_does_not_wait_behind_the_many_steps_of_a_large_one() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let large = db.run().await;
    for state in ["A", "B", "C", "D"] {
        let taken = rooms.take(&ask(large, state, gib(2, 1))).await.unwrap();
        assert_eq!(taken.choice, Choice::On(only), "one run may use it all");
    }
    let more = ["E", "F"].map(|state| ask(large, state, gib(2, 1)));
    for next in &more {
        assert!(waits(&rooms, next).await);
    }
    let small = ask(db.run().await, "PACKAGE", gib(2, 1));
    assert!(waits(&rooms, &small).await);
    db.waited(large, "E", 5).await;
    let waiting = rooms.waiting(&tenant(), large).await.unwrap();
    let told: Vec<_> = waiting
        .iter()
        .map(|w| (w.state.as_str(), w.ahead))
        .collect();
    assert_eq!(
        told,
        [("E", Some(0)), ("F", Some(1))],
        "as each was told when it last asked"
    );
    assert_eq!(waiting[0].waited.as_secs() / 60, 5);

    rooms.give_back(&tenant(), large, "A").await.unwrap();
    for next in &more {
        assert!(waits(&rooms, next).await, "the room is the small run's");
    }
    assert_eq!(rooms.take(&small).await.unwrap().choice, Choice::On(only));

    rooms.give_back(&tenant(), large, "B").await.unwrap();
    assert!(waits(&rooms, &more[1]).await, "within a run the oldest");
    assert_eq!(rooms.take(&more[0]).await.unwrap().choice, Choice::On(only));
    db.drop().await;
}

#[tokio::test]
async fn of_two_runs_that_hold_nothing_the_one_served_longest_ago_goes_first() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(2, 1))).await;
    let rooms = db.rooms();
    let (first, second) = (db.run().await, db.run().await);
    for run in [first, second] {
        let one = ask(run, "ONE", gib(2, 1));
        assert_eq!(rooms.take(&one).await.unwrap().choice, Choice::On(only));
        if run == first {
            rooms.give_back(&tenant(), first, "ONE").await.unwrap();
        }
    }
    let younger = ask(first, "TWO", gib(2, 1));
    let older = ask(second, "TWO", gib(2, 1));
    assert!(waits(&rooms, &older).await);
    assert!(waits(&rooms, &younger).await);

    rooms.give_back(&tenant(), second, "ONE").await.unwrap();
    assert!(waits(&rooms, &older).await, "its run had room last");
    assert_eq!(rooms.take(&younger).await.unwrap().choice, Choice::On(only));
    db.drop().await;
}

#[tokio::test]
async fn small_steps_use_room_a_large_one_cannot_until_it_has_waited_long() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let busy = db.run().await;
    let large = ask_of(OTHER, db.run_of(OTHER).await, "LARGE", gib(8, 4));
    let long = ask(busy, "LONG", gib(5, 1));
    assert_eq!(rooms.take(&long).await.unwrap().choice, Choice::On(only));
    assert!(waits(&rooms, &large).await);
    for state in ["S1", "S2"] {
        let took = rooms.take(&ask(busy, state, gib(1, 1))).await.unwrap();
        assert_eq!(
            took.choice,
            Choice::On(only),
            "the large step has no use for what is free"
        );
    }

    db.waited(large.run, "LARGE", 11).await;
    let small = ["S3", "S4", "S5"].map(|state| ask(busy, state, gib(1, 1)));
    for ended in ["S1", "S2", "LONG"] {
        for next in &small {
            assert!(waits(&rooms, next).await, "the room is kept from now on");
        }
        rooms.give_back(&tenant(), busy, ended).await.unwrap();
    }
    for next in &small {
        assert!(waits(&rooms, next).await);
    }
    assert_eq!(rooms.take(&large).await.unwrap().choice, Choice::On(only));
    db.drop().await;
}

#[tokio::test]
async fn a_person_and_the_teams_they_own_are_one_customer() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let person = Uuid::new_v4().to_string();
    let own = TenantId::for_consumer_user(&person).unwrap();
    let busy = db.run_of(own.as_str()).await;
    for state in ["A", "B"] {
        let taken = rooms
            .take(&ask_of(own.as_str(), busy, state, gib(4, 2)))
            .await
            .unwrap();
        assert_eq!(taken.choice, Choice::On(only));
    }
    let mut teams = Vec::new();
    for _ in 0..2 {
        let team = db.team(&person).await;
        let next = ask_of(&team, db.run_of(&team).await, "TEST", gib(4, 2));
        assert!(waits(&rooms, &next).await);
        teams.push(next);
    }
    let other = ask_of(OTHER, db.run_of(OTHER).await, "TEST", gib(4, 2));
    assert!(waits(&rooms, &other).await);

    rooms.give_back(&own, busy, "A").await.unwrap();
    for next in &teams {
        assert!(waits(&rooms, next).await, "its owner holds room already");
    }
    assert_eq!(rooms.take(&other).await.unwrap().choice, Choice::On(only));
    db.drop().await;
}

#[tokio::test]
async fn a_large_step_that_waited_long_has_its_turn_and_its_customer_no_second_one_soon() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let busy = db.run().await;
    let small = ask(busy, "SMALL", gib(4, 2));
    let large = ask(busy, "LARGE", gib(8, 4));
    let other = ask_of(OTHER, db.run_of(OTHER).await, "TEST", gib(2, 1));

    assert_eq!(rooms.take(&small).await.unwrap().choice, Choice::On(only));
    assert!(waits(&rooms, &large).await);
    db.waited(busy, "LARGE", 11).await;
    assert!(
        waits(&rooms, &other).await,
        "the free room is kept for the step that waited long"
    );
    rooms.give_back(&tenant(), busy, "SMALL").await.unwrap();
    assert_eq!(rooms.take(&large).await.unwrap().choice, Choice::On(only));

    rooms.give_back(&tenant(), busy, "LARGE").await.unwrap();
    assert_eq!(rooms.take(&small).await.unwrap().choice, Choice::On(only));
    assert!(waits(&rooms, &large).await);
    db.waited(busy, "LARGE", 11).await;
    assert_eq!(
        rooms.take(&other).await.unwrap().choice,
        Choice::On(only),
        "a customer goes ahead for a long wait once in ten minutes"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_large_step_goes_to_the_large_server_or_waits_and_never_to_a_small_one() {
    let Some(db) = Db::new().await else { return };
    db.member(Some(gib(3, 1))).await;
    let large = db.member(Some(gib(20, 6))).await;
    let rooms = db.rooms();
    let (first, second) = (db.run().await, db.run().await);

    let heavy = ask(first, "CHECK", gib(16, 4));
    assert_eq!(rooms.take(&heavy).await.unwrap().choice, Choice::On(large));
    assert_eq!(
        rooms.take(&heavy).await.unwrap().choice,
        Choice::On(large),
        "an ask whose answer was lost is answered the same and takes nothing more"
    );
    let next = ask(second, "CHECK", gib(8, 2));
    assert!(matches!(
        rooms.take(&next).await.unwrap().choice,
        Choice::Full { .. }
    ));
    let waiting = rooms.waiting(&tenant(), second).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].room, gib(8, 2));
    let waits_for = chrono::Utc::now() - waiting[0].since;
    assert!(waits_for.num_seconds().abs() < 60, "{waits_for}");
    assert_eq!(
        rooms
            .take(&ask(second, "LINT", gib(2, 1)))
            .await
            .unwrap()
            .choice,
        Choice::On(large),
        "the step that waits has no use for the large server's 4 GiB"
    );

    rooms.give_back(&tenant(), first, "CHECK").await.unwrap();
    assert_eq!(rooms.take(&next).await.unwrap().choice, Choice::On(large));
    assert!(rooms.waiting(&tenant(), second).await.unwrap().is_empty());
    assert_eq!(
        rooms
            .take(&ask(first, "CHECK", gib(32, 4)))
            .await
            .unwrap()
            .choice,
        Choice::TooLarge {
            most: Some(gib(20, 6))
        }
    );
    db.drop().await;
}

#[test]
fn the_statement_for_a_server_short_of_disk_space_passes_pg_strict() {
    assert!(unbounded_writes(SHORT_OF_DISK_SQL).is_empty());
}

#[tokio::test]
async fn a_server_short_of_disk_space_keeps_its_steps_and_is_given_no_other() {
    let Some(db) = Db::new().await else { return };
    let node = db.member(Some(gib(20, 8))).await;
    let rooms = db.rooms();
    let (first, second) = (db.run().await, db.run().await);
    let there = ask(first, "CHECK", gib(4, 1));
    let next = ask(second, "CHECK", gib(4, 1));
    assert_eq!(rooms.take(&there).await.unwrap().choice, Choice::On(node));

    rooms.short_of_disk(node, true).await.unwrap();
    assert_eq!(rooms.take(&there).await.unwrap().choice, Choice::On(node));
    assert!(matches!(
        rooms.take(&next).await.unwrap().choice,
        Choice::Full { .. }
    ));
    let servers = rooms.servers().await.unwrap();
    assert!(servers.waits_for_disk(&next.room, None));

    rooms.short_of_disk(node, false).await.unwrap();
    assert_eq!(rooms.take(&next).await.unwrap().choice, Choice::On(node));
    let unknown = NodeId::new();
    assert!(rooms.short_of_disk(unknown, true).await.is_err());
    db.drop().await;
}

/// zaru Q-139: production's three small servers name `0` CPUs and `0` GiB.
#[tokio::test]
async fn a_server_that_lends_nothing_is_never_given_a_step() {
    let Some(db) = Db::new().await else { return };
    for _ in 0..3 {
        db.member(Some(gib(0, 0))).await;
    }
    let large = db.member(Some(gib(16, 7))).await;
    let rooms = db.rooms();
    let run = db.run().await;
    for n in 0..7 {
        let small = ask(run, &format!("SMALL_{n}"), gib(1, 1));
        assert_eq!(rooms.take(&small).await.unwrap().choice, Choice::On(large));
    }
    let next = ask(run, "SMALL_7", gib(1, 1));
    assert!(matches!(
        rooms.take(&next).await.unwrap().choice,
        Choice::Full { .. }
    ));
    db.drop().await;
}

#[tokio::test]
async fn steps_that_ask_at_the_same_moment_are_never_given_the_same_room() {
    let Some(db) = Db::new().await else { return };
    db.member(Some(gib(8, 8))).await;
    let mut asks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let run = db.run().await;
        let rooms = db.rooms();
        asks.spawn(async move { rooms.take(&ask(run, "TEST", gib(3, 1))).await.unwrap() });
    }
    let placed = asks
        .join_all()
        .await
        .into_iter()
        .filter(|found| matches!(found.choice, Choice::On(_)))
        .count();
    assert_eq!(placed, 2, "8 GiB hold two steps of 3 GiB");
    db.drop().await;
}

#[tokio::test]
async fn a_run_that_ended_without_giving_its_room_back_holds_none() {
    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let (lost, next) = (db.run().await, db.run().await);
    rooms.take(&ask(lost, "TEST", gib(8, 4))).await.unwrap();
    let waits = ask(next, "TEST", gib(8, 4));
    assert!(matches!(
        rooms.take(&waits).await.unwrap().choice,
        Choice::Full { .. }
    ));
    sqlx::query("UPDATE workflow_executions SET status = 'failed' WHERE id = $1")
        .bind(lost)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(rooms.take(&waits).await.unwrap().choice, Choice::On(only));
    db.drop().await;
}

/// Of the runs on record as unfinished, those are looked at that hold room,
/// and those whose waiting steps have stopped asking.
#[tokio::test]
async fn unfinished_runs_that_hold_room_or_stopped_asking_are_named() {
    use aegis_orchestrator_core::application::ended_runs::UnfinishedRuns;
    use aegis_orchestrator_core::infrastructure::cluster::ended_runs_repo::PgUnfinishedRuns;

    let Some(db) = Db::new().await else { return };
    let only = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let named = PgUnfinishedRuns::new(db.pool.clone());
    let (holds, silent, asks) = (db.run().await, db.run().await, db.run().await);
    let took = rooms.take(&ask(holds, "TEST", gib(8, 4))).await.unwrap();
    assert_eq!(took.choice, Choice::On(only));
    for waits in [silent, asks] {
        rooms.take(&ask(waits, "TEST", gib(8, 4))).await.unwrap();
    }
    sqlx::query(
        "UPDATE step_room SET last_asked_at = now() - interval '6 minutes' WHERE execution_id = $1",
    )
    .bind(silent)
    .execute(&db.pool)
    .await
    .unwrap();

    let mut found = named.unfinished().await.unwrap();
    found.sort();
    let mut expected = vec![holds, silent];
    expected.sort();
    assert_eq!(found, expected);

    sqlx::query("UPDATE workflow_executions SET status = 'failed' WHERE id = $1")
        .bind(holds)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(named.unfinished().await.unwrap(), vec![silent]);
    assert_eq!(
        rooms
            .take(&ask(asks, "TEST", gib(8, 4)))
            .await
            .unwrap()
            .choice,
        Choice::On(only),
        "the room of the run that ended is lent again"
    );
    db.drop().await;
}

/// A run that holds no room and waits for none is looked at too, once it
/// stands still (zaru ITEM-2062). One that is starting is not: the workflow
/// engine does not know it yet.
#[tokio::test]
async fn a_running_run_that_holds_no_room_is_named_once_it_stands_still() {
    use aegis_orchestrator_core::application::ended_runs::UnfinishedRuns;
    use aegis_orchestrator_core::infrastructure::cluster::ended_runs_repo::PgUnfinishedRuns;

    let Some(db) = Db::new().await else { return };
    let named = PgUnfinishedRuns::new(db.pool.clone());
    let (still, starting) = (db.run().await, db.run().await);
    db.run().await;
    assert!(
        named.unfinished().await.unwrap().is_empty(),
        "all just moved"
    );
    for (run, status) in [(still, "running"), (starting, "pending")] {
        sqlx::query(
            "UPDATE workflow_executions SET status = $2, \
             last_transition_at = now() - interval '6 minutes' WHERE id = $1",
        )
        .bind(run)
        .bind(status)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    assert_eq!(named.unfinished().await.unwrap(), vec![still]);

    sqlx::query("UPDATE workflow_executions SET status = 'completed' WHERE id = $1")
        .bind(still)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(named.unfinished().await.unwrap().is_empty());
    db.drop().await;
}

/// Of the workflow runs that were cancelled, failed or timed out, those with
/// an unfinished agent are named, each once and in pages: not one whose agents
/// have all ended, not one that completed or goes on, and none for another
/// workspace's agent (ITEM-695).
#[tokio::test]
async fn ended_runs_with_an_unfinished_agent_are_named_in_pages() {
    use aegis_orchestrator_core::application::cancelled_run_agents::RunsWithAgentsLeft;
    use aegis_orchestrator_core::infrastructure::cluster::ended_runs_repo::PgRunsWithAgentsLeft;

    let Some(db) = Db::new().await else { return };
    let mut left = vec![db.run().await, db.run().await, db.run().await];
    let (done, going, completed) = (db.run().await, db.run().await, db.run().await);
    for (run, status) in [
        (left[0], "cancelled"),
        (left[1], "failed"),
        (left[2], "timed_out"),
        (done, "failed"),
        (completed, "completed"),
    ] {
        sqlx::query("UPDATE workflow_executions SET status = $2 WHERE id = $1")
            .bind(run)
            .bind(status)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let of = |run: Uuid| format!(r#"{{"workflow_execution_id": "{run}"}}"#);
    for (tenant, input, status) in [
        (TENANT, of(left[0]), "running"),
        (TENANT, of(left[1]), "pending"),
        (TENANT, of(left[1]), "running"),
        (TENANT, of(left[2]), "running"),
        (TENANT, of(left[2]), "completed"),
        (TENANT, of(done), "completed"),
        (OTHER, of(done), "running"),
        (TENANT, of(going), "running"),
        (TENANT, of(completed), "running"),
        (TENANT, "{}".to_string(), "running"),
        (
            TENANT,
            r#"{"workflow_execution_id": "none"}"#.to_string(),
            "running",
        ),
    ] {
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO executions (id, tenant_id, agent_id, input, status, \
             security_context_name) VALUES ($1, $2, $3, $4::text::jsonb, $5, 'zaru-free')",
        )
        .bind(Uuid::new_v4())
        .bind(tenant)
        .bind(Uuid::new_v4())
        .bind(input)
        .bind(status)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    left.sort();

    let runs = PgRunsWithAgentsLeft::new(db.pool.clone());
    assert_eq!(runs.left(None, 10).await.unwrap(), left);
    assert_eq!(runs.left(None, 2).await.unwrap(), left[..2]);
    assert_eq!(runs.left(Some(left[1]), 2).await.unwrap(), left[2..]);
    db.drop().await;
}

/// Of the runs asked about, those on record as ended are named: never one
/// that goes on, nor one that is not on record. An agent execution counts
/// only where agent executions are asked about.
#[tokio::test]
async fn only_runs_on_record_as_ended_are_named_as_ended() {
    use aegis_orchestrator_core::application::held_runs::RunRecords;
    use aegis_orchestrator_core::infrastructure::cluster::run_records_repo::PgRunRecords;

    let Some(db) = Db::new().await else { return };
    let (going, not_asked) = (db.run().await, db.run().await);
    let mut ended = Vec::new();
    for status in ["completed", "failed", "cancelled", "timed_out"] {
        let run = db.run().await;
        sqlx::query("UPDATE workflow_executions SET status = $2 WHERE id = $1")
            .bind(run)
            .bind(status)
            .execute(&db.pool)
            .await
            .unwrap();
        ended.push(run);
    }
    sqlx::query("UPDATE workflow_executions SET status = 'failed' WHERE id = $1")
        .bind(not_asked)
        .execute(&db.pool)
        .await
        .unwrap();
    let (agent_going, agent_ended) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, status) in [(agent_going, "running"), (agent_ended, "completed")] {
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO executions (id, tenant_id, agent_id, input, status, \
             security_context_name) VALUES ($1, $2, $3, '{}', $4, 'zaru-free')",
        )
        .bind(id)
        .bind(TENANT)
        .bind(Uuid::new_v4())
        .bind(status)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let mut asked = vec![going, Uuid::new_v4(), agent_going, agent_ended];
    asked.extend(&ended);
    ended.sort();
    let mut found = PgRunRecords::of_workflow_runs(db.pool.clone())
        .ended(&asked)
        .await
        .unwrap();
    found.sort();
    assert_eq!(found, ended);

    ended.push(agent_ended);
    ended.sort();
    let mut found = PgRunRecords::of_every_run(db.pool.clone())
        .ended(&asked)
        .await
        .unwrap();
    found.sort();
    assert_eq!(found, ended);
    db.drop().await;
}

#[tokio::test]
async fn a_member_that_drains_or_restarts_gets_no_step_and_one_that_left_does_not_count() {
    let Some(db) = Db::new().await else { return };
    let large = db.member(Some(gib(20, 6))).await;
    db.member(Some(gib(3, 1))).await;
    let rooms = db.rooms();
    let heavy = ask(db.run().await, "TEST", gib(8, 4));
    sqlx::query("UPDATE cluster_nodes SET status = 'draining' WHERE node_id = $1")
        .bind(large.0)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        rooms.take(&heavy).await.unwrap().choice,
        Choice::Full { .. }
    ));
    sqlx::query(
        "UPDATE cluster_nodes SET lease_expires_at = now() - interval '11 minutes' \
         WHERE node_id = $1",
    )
    .bind(large.0)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rooms.take(&heavy).await.unwrap().choice,
        Choice::TooLarge {
            most: Some(gib(3, 1))
        }
    );
    db.member(None).await;
    assert!(
        matches!(
            rooms.take(&heavy).await.unwrap().choice,
            Choice::Full { .. }
        ),
        "a member that has not said what it lends may be large enough"
    );
    db.drop().await;
}

#[tokio::test]
async fn the_room_a_state_has_is_read_back_for_its_own_workspace_only() {
    let Some(db) = Db::new().await else { return };
    let node = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let run = db.run().await;
    let held = |tenant: TenantId| {
        let rooms = &rooms;
        async move { rooms.held(&tenant, run, "CHECK").await.unwrap() }
    };
    assert_eq!(held(tenant()).await, None, "it did not ask");
    let other = db.run().await;
    rooms.take(&ask(other, "ALL", gib(8, 4))).await.unwrap();
    rooms.take(&ask(run, "CHECK", gib(2, 1))).await.unwrap();
    assert_eq!(held(tenant()).await, None, "it waits");
    rooms.give_back(&tenant(), other, "ALL").await.unwrap();
    rooms.take(&ask(run, "CHECK", gib(2, 1))).await.unwrap();
    assert_eq!(held(tenant()).await, Some((node, gib(2, 1))));
    assert_eq!(held(TenantId::new("u-9").unwrap()).await, None);
    rooms.give_back(&tenant(), run, "CHECK").await.unwrap();
    assert_eq!(held(tenant()).await, None, "it gave it back");
    db.drop().await;
}

#[tokio::test]
async fn the_relay_is_given_no_step_however_much_it_has() {
    let Some(db) = Db::new().await else { return };
    let relay = db.member(Some(gib(64, 32))).await;
    let worker = db.member(Some(gib(8, 4))).await;
    sqlx::query("UPDATE cluster_nodes SET role = 'relaycoordinator' WHERE node_id = $1")
        .bind(relay.0)
        .execute(&db.pool)
        .await
        .unwrap();
    let run = db.run().await;
    assert_eq!(
        db.rooms()
            .take(&ask(run, "TEST", gib(4, 2)))
            .await
            .unwrap()
            .choice,
        Choice::On(worker)
    );
    db.drop().await;
}

/// The rooms on a server that count, by the state that has each: a build ends
/// those an earlier core's builds left (zaru ITEM-2160).
#[tokio::test]
async fn the_states_that_have_room_on_a_server_are_named() {
    let Some(db) = Db::new().await else { return };
    let node = db.member(Some(gib(8, 4))).await;
    let rooms = db.rooms();
    let (has, ended, waits) = (db.run().await, db.run().await, db.run().await);
    for run in [has, ended] {
        let took = rooms.take(&ask(run, "IMAGE", gib(4, 2))).await.unwrap();
        assert_eq!(took.choice, Choice::On(node));
    }
    rooms.take(&ask(waits, "IMAGE", gib(4, 2))).await.unwrap();
    sqlx::query("UPDATE workflow_executions SET status = 'failed' WHERE id = $1")
        .bind(ended)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        rooms.taken_on(node).await.unwrap(),
        [(tenant(), has, "IMAGE".to_string())]
    );
    assert!(rooms.taken_on(NodeId::new()).await.unwrap().is_empty());
    db.drop().await;
}

/// zaru ITEM-2160: a build runs beside the steps of its server.
#[tokio::test]
async fn a_build_and_the_steps_of_its_server_never_take_more_than_it_lends() {
    struct Unread;
    #[async_trait::async_trait]
    impl DeclaredStates for Unread {
        async fn state(&self, _: &TenantId, _: Uuid, _: &str) -> Result<WorkflowState, String> {
            Err("a build asks for no manifest".to_string())
        }
    }

    let Some(db) = Db::new().await else { return };
    let node = db.member(None).await;
    let other = db.member(Some(gib(64, 32))).await;
    let rooms = db.rooms();
    let service = StepRooms::new(Arc::new(db.rooms()), Arc::new(Unread), false);
    service.lend(node, Some(gib(16, 7)), None).await.unwrap();
    let (stepping, building) = (db.run().await, db.run().await);
    let step = StepAsk {
        only: Some(node),
        ..ask(stepping, "CHECK", gib(12, 3))
    };
    let tenant = tenant();
    let build = |room, seconds| {
        let within = Duration::from_secs(seconds);
        service.take_for_build(&tenant, building, "IMAGE", room, within)
    };

    assert_eq!(rooms.take(&step).await.unwrap().choice, Choice::On(node));
    assert!(
        matches!(build(gib(6, 4), 1).await, Err(NoRoomForBuild::TimedOut(_))),
        "4 GiB are left, and the room of {other} is no use to it"
    );
    assert!(matches!(
        build(gib(20, 4), 1).await,
        Err(NoRoomForBuild::Refused(_))
    ));

    rooms.give_back(&tenant, stepping, "CHECK").await.unwrap();
    let running = build(gib(6, 4), 60).await.expect("the step ended");
    assert_eq!(
        rooms.held(&tenant, building, "IMAGE").await.unwrap(),
        Some((node, gib(6, 4)))
    );
    assert!(
        matches!(rooms.take(&step).await.unwrap().choice, Choice::Full { .. }),
        "a step waits for a build as for a step"
    );
    drop(running);
    let mut left = 50;
    while rooms.take(&step).await.unwrap().choice != Choice::On(node) {
        left -= 1;
        assert!(left > 0, "a build that ended gives its room back");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    db.drop().await;
}

/// zaru ITEM-2313: `aegis node room` and Zaru's cluster page read this.
#[tokio::test]
async fn the_overview_shows_what_each_server_lends_what_is_taken_and_how_many_states_wait() {
    let Some(db) = Db::new().await else { return };
    let large = db.member(Some(gib(16, 7))).await;
    let none = db.member(Some(gib(0, 0))).await;
    let silent = db.member(None).await;
    let rooms = db.rooms();
    let run = db.run().await;
    rooms.take(&ask(run, "CHECK", gib(8, 4))).await.unwrap();
    rooms.take(&ask(run, "TEST", gib(8, 4))).await.unwrap();

    let view = PgClusterOverview::new(db.pool.clone(), None)
        .step_room()
        .await
        .unwrap();
    assert_eq!(view.waiting, 1);
    let of = |node: NodeId| {
        let server = view
            .servers
            .iter()
            .find(|server| server.node_id == node.0.to_string())
            .unwrap();
        assert!(server.takes_steps);
        (server.lends, server.taken)
    };
    assert_eq!(of(large), (Some(gib(16, 7)), gib(8, 4)));
    assert_eq!(of(none), (Some(gib(0, 0)), gib(0, 0)));
    assert_eq!(of(silent), (None, gib(0, 0)));

    rooms.short_of_disk(large, true).await.unwrap();
    let view = PgClusterOverview::new(db.pool.clone(), None)
        .step_room()
        .await
        .unwrap();
    for server in &view.servers {
        let short = server.node_id == large.0.to_string();
        assert_eq!(server.takes_steps, !short, "{server:?}");
    }

    let me = NodeId::new();
    let alone = PgClusterOverview::new(db.pool.clone(), Some(me));
    PgStepRoomRepository::new(db.pool.clone(), Some(me))
        .lend(me, gib(8, 4))
        .await
        .unwrap();
    let servers = alone.overview().await.unwrap().step_room.servers;
    assert_eq!(servers.len(), 1, "a node in no cluster shows itself alone");
    assert_eq!(servers[0].lends, Some(gib(8, 4)));
    db.drop().await;
}

fn config_with_database(url: &str) -> NodeConfigManifest {
    let database: DatabaseConfig = serde_json::from_value(serde_json::json!({ "url": url }))
        .expect("a database section with only a url");
    let mut config = NodeConfigManifest::default();
    config.spec.database = Some(database);
    config
}

/// A command never changes the schema of the orchestrator that is running, and
/// does not work on one it does not know.
#[tokio::test]
async fn a_command_applies_no_migration_and_refuses_an_older_or_a_newer_database() {
    let Some(db) = Db::new().await else { return };
    let bouncer = url("AEGIS_TEST_PGBOUNCER_URL").unwrap();
    let (server, _) = bouncer.rsplit_once('/').unwrap();
    let config = config_with_database(&format!("{server}/{}", db.name));
    connect_postgres_as_it_is(&config).await.unwrap();

    let newest = MIGRATOR.iter().map(|m| m.version).max().unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = ''::bytea WHERE version = $1")
        .bind(newest)
        .execute(&db.pool)
        .await
        .unwrap();
    let refused = connect_postgres_as_it_is(&config).await.unwrap_err();
    assert!(
        refused.to_string().contains("with another text"),
        "{refused:#}"
    );

    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'of a later release', true, ''::bytea, 0)",
    )
    .bind(newest + 1)
    .execute(&db.pool)
    .await
    .unwrap();
    let refused = connect_postgres_as_it_is(&config).await.unwrap_err();
    assert!(
        refused.to_string().contains("newer than this aegis"),
        "{refused:#}"
    );

    sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= $1")
        .bind(newest)
        .execute(&db.pool)
        .await
        .unwrap();
    let refused = connect_postgres_as_it_is(&config).await.unwrap_err();
    assert!(
        refused.to_string().contains("older than this aegis"),
        "{refused:#}"
    );
    let applied: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1)")
            .bind(newest)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(!applied, "the command applied migration {newest}");
    db.drop().await;
}

#[tokio::test]
async fn a_database_that_does_not_answer_is_not_called_a_node_without_one() {
    let nowhere = config_with_database("postgres://aegis:pw@aegis-test.invalid:5432/aegis");
    let refused = connect_postgres_as_it_is(&nowhere).await.unwrap_err();
    assert!(
        refused.to_string().contains("did not answer"),
        "{refused:#}"
    );
    let refused = connect_postgres_as_it_is(&NodeConfigManifest::default())
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("no database"), "{refused:#}");
}

#[tokio::test]
async fn a_node_outside_a_cluster_is_the_one_server_there_is() {
    let Some(db) = Db::new().await else { return };
    let me = NodeId::new();
    let rooms = PgStepRoomRepository::new(db.pool.clone(), Some(me));
    rooms.lend(me, gib(8, 4)).await.unwrap();
    let run = db.run().await;
    assert_eq!(
        rooms
            .take(&ask(run, "TEST", gib(4, 2)))
            .await
            .unwrap()
            .choice,
        Choice::On(me)
    );
    db.drop().await;
}
