// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Which of its workspace's secrets an edge host was sent (zaru ITEM-907),
//! against a real PostgreSQL: each by its name, with when it was first and
//! last sent and for which run, also after the host is revoked, so that a
//! workspace knows what to change when a machine is lost.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the test says it was skipped
//! and passes.

use std::collections::BTreeSet;

use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository,
};
use aegis_orchestrator_core::domain::edge_secrets::EdgeSecretLog;
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::edge::secret_log::PgEdgeSecretLog;
use aegis_orchestrator_core::infrastructure::edge::PgEdgeDaemonRepository;
use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_edge_secrets_sent_{}", Uuid::new_v4().simple());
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
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

fn edge_of(tenant: &TenantId) -> EdgeDaemon {
    EdgeDaemon {
        node_id: NodeId::new(),
        tenant_id: tenant.clone(),
        public_key: vec![7; 32],
        capabilities: EdgeCapabilities::default(),
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at: None,
        enrolled_at: Utc::now(),
        display_name: "edge-1".into(),
    }
}

#[tokio::test]
async fn a_workspace_can_tell_which_secrets_a_lost_machine_was_sent() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let log = PgEdgeSecretLog::new(db.pool.clone());
    let tenant = TenantId::new("t-2f1e0d9c-8b7a-4655-9443-3221100ffeed").unwrap();
    let other = TenantId::new("t-7c6b5a49-3827-4165-8432-1000aabbccdd").unwrap();
    let edge = edge_of(&tenant);
    let host = edge.node_id;
    edges.upsert(&edge).await.expect("enroll");
    let names = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    };

    assert!(log.sent(&tenant, &host).await.unwrap().is_empty());
    let both = names(&["registry/push#token", "deploy/key#pem"]);
    let enrolled = edge.enrolment();
    log.sending(&enrolled, Some("run-1"), &both).await.unwrap();
    let again = names(&["registry/push#token"]);
    log.sending(&enrolled, Some("run-2"), &again).await.unwrap();

    edges.revoke(&host, Utc::now()).await.expect("revoke");
    let sent = log.sent(&tenant, &host).await.unwrap();
    let seen: Vec<_> = sent
        .iter()
        .map(|s| (s.name.as_str(), s.last_run.as_deref()))
        .collect();
    assert_eq!(
        seen,
        [
            ("deploy/key#pem", Some("run-1")),
            ("registry/push#token", Some("run-2")),
        ]
    );
    assert_eq!(sent[0].first_sent_at, sent[0].last_sent_at);
    assert!(sent[1].first_sent_at < sent[1].last_sent_at);
    assert!(log.sent(&other, &host).await.unwrap().is_empty());

    // A machine that is revoked, or was never enrolled, is recorded for
    // nothing, and so is sent nothing.
    for machine in [enrolled.clone(), edge_of(&tenant).enrolment()] {
        assert!(log.sending(&machine, None, &both).await.is_err());
    }
    assert_eq!(log.sent(&tenant, &host).await.unwrap(), sent);

    // Enrolled anew, for another workspace: what is sent to the machine under
    // its earlier enrolment is recorded for neither.
    let mut anew = edge.clone();
    anew.tenant_id = other.clone();
    anew.enrolled_at = Utc::now();
    edges.upsert(&anew).await.expect("enroll anew");
    assert!(log.sending(&enrolled, None, &both).await.is_err());
    assert!(log.sent(&other, &host).await.unwrap().is_empty());
    assert_eq!(log.sent(&tenant, &host).await.unwrap(), sent);
    let its_own = log.sending(&anew.enrolment(), None, &again).await;
    its_own.unwrap();
    assert_eq!(log.sent(&other, &host).await.unwrap().len(), 1);

    db.remove().await;
}
