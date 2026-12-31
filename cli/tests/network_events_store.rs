// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The network layer's events in `network_events` (AEGIS ADR-169 D11),
//! against a real PostgreSQL with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: an event of each kind is stored in the order recorded, with
//! its tenant, run, state, container role and workload identity, its host
//! and port, and the whole event; a name PostgreSQL cannot hold as it is, is
//! stored all the same.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::network_decision::DenyReason;
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::domain::network_policy::{Protocol, TlsMode};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::network_layer::events::RecordedNetworkEvents;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgRow};
use sqlx::Row;
use uuid::Uuid;

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct Db {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_netevents_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { server, name, pool })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

fn context(run: Uuid) -> NetworkEventContext {
    NetworkEventContext {
        tenant_id: "t-a".to_string(),
        execution_id: run,
        state_name: Some("build".to_string()),
        container_role: "step".to_string(),
        workload_identity: Some("run-identity".to_string()),
    }
}

/// The rows of `run`, oldest first, once there are `at_least` of them: the
/// network layer does not wait for the database, so neither does `record`.
async fn stored(pool: &PgPool, run: Uuid, at_least: usize) -> Vec<PgRow> {
    for _ in 0..200 {
        let rows = sqlx::query(
            "SELECT tenant_id, state_name, container_role, workload_identity, kind, host, port, \
             event FROM network_events WHERE execution_id = $1 ORDER BY id",
        )
        .bind(run)
        .fetch_all(pool)
        .await
        .expect("read network_events");
        if rows.len() >= at_least {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("fewer than {at_least} events of the run were stored");
}

#[tokio::test]
async fn an_event_of_each_kind_is_stored_with_whose_it_is() {
    let Some(db) = Db::new().await else {
        return;
    };
    let events = RecordedNetworkEvents::new(EventBus::new(16), Some(db.pool.clone()));
    let run = Uuid::new_v4();
    let at = chrono::Utc::now();
    let connection_id = Uuid::new_v4();
    events.record(NetworkEvent::NetworkConnectionAllowed {
        context: context(run),
        connection_id,
        rule: "example.org:443".to_string(),
        host: "example.org".to_string(),
        port: 443,
        protocol: Some(Protocol::Tls),
        resolved_address: IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)),
        tls: TlsMode::Passthrough,
        at,
    });
    events.record(NetworkEvent::NetworkConnectionDenied {
        context: context(run),
        host: Some("other.example.org".to_string()),
        port: 8443,
        protocol: Some(Protocol::Tls),
        reason: DenyReason::NotInPolicy,
        at,
    });
    events.record(NetworkEvent::NetworkConnectionClosed {
        context: context(run),
        connection_id,
        host: "example.org".to_string(),
        port: 443,
        bytes_in: 10,
        bytes_out: 20,
        duration_ms: 5,
        close_reason: "closed".to_string(),
        at,
    });
    events.record(NetworkEvent::NetworkDnsDenied {
        context: context(run),
        name: "db.example.org".to_string(),
        query_type: 1,
        count: 1,
        at,
    });
    // An event of another run is no row of this one.
    events.record(NetworkEvent::NetworkDnsDenied {
        context: context(Uuid::new_v4()),
        name: "elsewhere.example.org".to_string(),
        query_type: 1,
        count: 1,
        at,
    });

    let rows = stored(&db.pool, run, 4).await;
    assert_eq!(rows.len(), 4);
    let kinds: Vec<String> = rows.iter().map(|row| row.get("kind")).collect();
    assert_eq!(
        kinds,
        [
            "NetworkConnectionAllowed",
            "NetworkConnectionDenied",
            "NetworkConnectionClosed",
            "NetworkDnsDenied",
        ]
    );
    for row in &rows {
        assert_eq!(row.get::<String, _>("tenant_id"), "t-a");
        let state: Option<String> = row.get("state_name");
        assert_eq!(state.as_deref(), Some("build"));
        assert_eq!(row.get::<String, _>("container_role"), "step");
        let identity: Option<String> = row.get("workload_identity");
        assert_eq!(identity.as_deref(), Some("run-identity"));
    }
    let host = |n: usize| rows[n].get::<Option<String>, _>("host");
    let port = |n: usize| rows[n].get::<Option<i32>, _>("port");
    assert_eq!(host(0).as_deref(), Some("example.org"));
    assert_eq!(port(0), Some(443));
    assert_eq!(host(1).as_deref(), Some("other.example.org"));
    assert_eq!(port(1), Some(8443));
    assert_eq!(host(3).as_deref(), Some("db.example.org"));
    assert_eq!(port(3), None);
    let denied: serde_json::Value = rows[1].get("event");
    assert_eq!(denied["event"], "network_connection_denied");
    assert_eq!(denied["reason"], "not_in_policy");
    assert_eq!(denied["context"]["execution_id"], run.to_string());
    let closed: serde_json::Value = rows[2].get("event");
    assert_eq!(closed["bytes_in"], 10);
    assert_eq!(closed["bytes_out"], 20);
    assert_eq!(events.not_stored(), 0);
    db.drop().await;
}

/// A container chooses the name it asks for. PostgreSQL holds no NUL in a
/// text: the refusal is stored all the same, the NUL replaced.
#[tokio::test]
async fn a_refused_name_postgres_cannot_hold_is_stored_all_the_same() {
    let Some(db) = Db::new().await else {
        return;
    };
    let events = RecordedNetworkEvents::new(EventBus::new(16), Some(db.pool.clone()));
    let run = Uuid::new_v4();
    events.record(NetworkEvent::NetworkConnectionDenied {
        context: context(run),
        host: Some("a\0b.example.org".to_string()),
        port: 443,
        protocol: None,
        reason: DenyReason::NotInPolicy,
        at: chrono::Utc::now(),
    });
    let rows = stored(&db.pool, run, 1).await;
    let host: Option<String> = rows[0].get("host");
    assert_eq!(host.as_deref(), Some("a\u{fffd}b.example.org"));
    let event: serde_json::Value = rows[0].get("event");
    assert_eq!(event["host"], "a\u{fffd}b.example.org");
    assert_eq!(events.not_stored(), 0);
    db.drop().await;
}
