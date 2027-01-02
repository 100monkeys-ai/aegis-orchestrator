// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Deleting a team or a tenant, or revoking an edge, revokes it (ADR-111
//! Addendum, DEC-111 clause 8, DEC-97 clause 7, DEC-117 clauses 4 and 6;
//! aegis-architecture ITEM-12, zaru ITEM-1475), against a real PostgreSQL:
//!
//! - every edge of the team's tenant is marked Revoked in the team's delete
//!   transaction, its row kept, and every token it holds blacklisted until it
//!   expires, so each edge's next envelope (Hello, RotateEdgeKey) is refused
//!   and a stream it holds ends at its next re-check (ADR-117 §C);
//! - a key rotation blacklists the token it was presented with, and no other;
//! - the team's tenant is marked deleted (`tenants.status`, `deleted_at`),
//!   losing nothing else;
//! - an enrolment token issued to the team before the delete, and redeemed
//!   after it, enrols nothing: no edge is written under a deleted tenant;
//! - the token a host of the team holds connects and renews nothing after the
//!   delete;
//! - another tenant's edges are untouched;
//! - a node id stays with the key of a machine that runs builds until it is
//!   revoked, and a group's pin with the machine that was pinned.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::cluster::NodeTokenIssuer;
use aegis_orchestrator_core::application::edge::enroll_edge::EnrollEdgeService;
use aegis_orchestrator_core::application::edge::issue_enrollment_token::IssueEnrollmentToken;
use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeGroup,
    EdgeGroupId, EdgeGroupRepository, EdgeSelector, EdgeStatus,
};
use aegis_orchestrator_core::domain::edge_enrollment::{MachineChoice, TokenIssuedBy};
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::domain::team::{TeamId, TeamRepository};
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    RotateEdgeKeyInner, RotateEdgeKeyRequest, SealNodeEnvelope,
};
use aegis_orchestrator_core::infrastructure::cluster::node_envelope::{node_token_id, seal};
use aegis_orchestrator_core::infrastructure::cluster::{
    EdgeDaemonKeys, EnvelopeError, NodeEnvelopeVerifier,
};
use aegis_orchestrator_core::infrastructure::edge::{
    PgEdgeDaemonRepository, PgEdgeGroupRepository, PgEnrollmentTokenRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::PgTeamRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository;
use async_trait::async_trait;
use base64::Engine;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signer, SigningKey};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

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
        let name = format!("aegis_team_delete_edges_{}", Uuid::new_v4().simple());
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

fn edge_of(tenant: &str) -> EdgeDaemon {
    let node_id = NodeId::new();
    EdgeDaemon {
        node_id,
        tenant_id: TenantId::new(tenant.to_string()).unwrap(),
        public_key: vec![7; 32],
        capabilities: EdgeCapabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            local_tools: Vec::new(),
            mount_points: Vec::new(),
            custom_labels: HashMap::new(),
            tags: Vec::new(),
        },
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at: None,
        enrolled_at: Utc::now(),
        display_name: format!("edge-{node_id}"),
    }
}

/// The `edge_daemons` rows of `tenant`, revoked ones included.
async fn edge_rows(pool: &PgPool, tenant: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM edge_daemons WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(pool)
        .await
        .expect("count the edge rows")
}

/// True when `node` is revoked, its row kept, and its tokens blacklisted.
async fn revoked(edges: &PgEdgeDaemonRepository, node: &NodeId) -> bool {
    edges.get(node).await.unwrap().is_none()
        && matches!(
            edges.edge_status(node).await.unwrap(),
            Some(EdgeStatus::Revoked { .. })
        )
        && edges
            .is_token_blacklisted(node, "a-token-issued-before-the-revocation")
            .await
            .unwrap()
}

/// True when `node` is enrolled and none of its tokens is blacklisted.
async fn enrolled(edges: &PgEdgeDaemonRepository, node: &NodeId) -> bool {
    edges.get(node).await.unwrap().is_some()
        && edges.edge_status(node).await.unwrap() == Some(EdgeStatus::Enrolled)
        && !edges.is_token_blacklisted(node, "a-token").await.unwrap()
}

/// A team whose tenant row exists, as `TeamService` provisions it.
async fn team(pool: &PgPool, tenant: &str, slug: &str) -> TeamId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(tenant)
    .execute(pool)
    .await
    .expect("insert the team's tenant");
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, $2, 'Team', 'sub-1', 'business', $3)",
    )
    .bind(id)
    .bind(slug)
    .bind(tenant)
    .execute(pool)
    .await
    .expect("insert a team");
    TeamId(id)
}

#[tokio::test]
async fn deleting_a_team_revokes_its_edges_and_marks_its_tenant_deleted() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let gone_tenant = "t-5b1f0a52-8f5e-4c1d-9a37-2f3d6f1c0e11";
    let kept_tenant = "t-0c9a7e43-1d2b-4f6a-8e5c-7b4a3d2e1f00";
    let gone = team(&db.pool, gone_tenant, "infra").await;
    let _kept = team(&db.pool, kept_tenant, "ops").await;
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let a = edge_of(gone_tenant);
    let b = edge_of(gone_tenant);
    let other = edge_of(kept_tenant);
    for e in [&a, &b, &other] {
        edges.upsert(e).await.expect("enroll an edge");
    }

    PgTeamRepository::new(db.pool.clone())
        .delete(&gone)
        .await
        .expect("delete the team");

    // The team's edges are revoked, their rows kept and their tokens
    // blacklisted.
    assert!(revoked(&edges, &a.node_id).await);
    assert!(revoked(&edges, &b.node_id).await);
    assert_eq!(
        edge_rows(&db.pool, gone_tenant).await,
        2,
        "the rows are kept"
    );
    assert!(edges
        .list_by_tenant(&TenantId::new(gone_tenant.to_string()).unwrap())
        .await
        .unwrap()
        .is_empty());
    // Another tenant's edge stays enrolled.
    assert!(enrolled(&edges, &other.node_id).await);

    let (status, deleted_at): (String, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT status, deleted_at FROM tenants WHERE slug = $1")
            .bind(gone_tenant)
            .fetch_one(&db.pool)
            .await
            .expect("the tenant row is kept");
    assert_eq!(status, "deleted");
    assert!(deleted_at.is_some());
    let (kept_status,): (String,) = sqlx::query_as("SELECT status FROM tenants WHERE slug = $1")
        .bind(kept_tenant)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(kept_status, "active");

    db.remove().await;
}

#[tokio::test]
async fn an_enrolment_redeemed_after_its_team_was_deleted_enrols_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = "t-9e8d7c6b-5a49-4382-a1b0-c9d8e7f6a5b4";
    let id = team(&db.pool, tenant, "infra").await;
    PgTeamRepository::new(db.pool.clone())
        .delete(&id)
        .await
        .expect("delete the team");

    // The enrolment token was issued to the team before the delete; its
    // redemption reaches the store with the team's tenant.
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let late = edge_of(tenant);
    assert!(
        edges.upsert(&late).await.is_err(),
        "no edge may be enrolled under a deleted tenant"
    );
    assert!(edges.get(&late.node_id).await.unwrap().is_none());

    db.remove().await;
}

const NODE_TOKEN_KEY: &str = "node-token-key";
const ISSUER: &str = "https://controller.example";

/// A Transit stand-in: signs with a keyed digest and verifies only its own
/// signatures.
struct Transit;

#[async_trait]
impl SecretStore for Transit {
    async fn read(
        &self,
        _: &str,
        _: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        unimplemented!()
    }
    async fn write(
        &self,
        _: &str,
        _: &str,
        _: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        unimplemented!()
    }
    async fn generate_dynamic(
        &self,
        _: &str,
        _: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        unimplemented!()
    }
    async fn renew_lease(
        &self,
        _: &str,
        _: std::time::Duration,
    ) -> Result<std::time::Duration, SecretsError> {
        unimplemented!()
    }
    async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
        unimplemented!()
    }
    async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        let mac = Sha256::new()
            .chain_update(key.as_bytes())
            .chain_update(data)
            .finalize();
        Ok(format!(
            "vault:v1:{}",
            base64::engine::general_purpose::STANDARD.encode(mac)
        ))
    }
    async fn transit_verify(
        &self,
        key: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        Ok(signature == self.transit_sign(key, data).await?)
    }
    async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
        unimplemented!()
    }
    async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
        unimplemented!()
    }
}

/// An enrolled host as it stands: its node, its key, and the token the
/// controller issued to it for its tenant.
struct Host {
    node: NodeId,
    key: SigningKey,
    token: String,
}

impl Host {
    async fn enrol(service: &EnrollEdgeService, enrolment: &str, tenant: &str, seed: u8) -> Self {
        let node = NodeId::new();
        let key = SigningKey::from_bytes(&[seed; 32]);
        service
            .enroll(
                enrolment,
                node,
                key.verifying_key().to_bytes().to_vec(),
                EdgeCapabilities::default(),
            )
            .await
            .expect("enrol a host under a live team");
        let now = Utc::now().timestamp();
        let token = NodeTokenIssuer::new(Arc::new(Transit), NODE_TOKEN_KEY.to_string())
            .issue(&serde_json::json!({
                "sub": node.0.to_string(), "role": "edge", "cap_hash": "",
                "iat": now, "exp": now + 3600, "tid": tenant,
            }))
            .await
            .expect("issue the host's token");
        Self { node, key, token }
    }

    /// The envelope the host opens its connection with.
    fn hello(&self) -> SealNodeEnvelope {
        seal(&self.key, self.token.clone(), b"hello".to_vec())
    }

    /// The request the host renews its token with, its key kept.
    fn renewal(&self) -> RotateEdgeKeyRequest {
        let public_key = self.key.verifying_key().to_bytes().to_vec();
        let nonce = vec![7u8; 32];
        let payload = RotateEdgeKeyInner {
            node_id: self.node.0.to_string(),
            new_public_key: public_key.clone(),
            nonce: nonce.clone(),
        }
        .encode_to_vec();
        let challenge = RotateEdgeKeyService::rotation_challenge(&self.node, &public_key, &nonce);
        RotateEdgeKeyRequest {
            current_envelope: Some(SealNodeEnvelope {
                node_security_token: self.token.clone(),
                signature: self.key.sign(&payload).to_bytes().to_vec(),
                payload,
                issued_at_ms: 0,
                nonce: Vec::new(),
            }),
            new_public_key: public_key,
            signature_with_new_key: self.key.sign(&challenge).to_bytes().to_vec(),
        }
    }
}

/// DEC-111 clause 8 (CLAUSE-1046): once a team is deleted, the token each of
/// its hosts holds opens no connection and renews nothing, and an enrolment
/// token issued to the team enrols neither a new host nor the same one again.
/// Another team's host keeps connecting and renewing.
#[tokio::test]
async fn a_deleted_teams_tokens_connect_renew_and_enrol_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let gone_tenant = "t-2d4f6a81-93b5-4c7e-8f10-a1b2c3d4e5f6";
    let kept_tenant = "t-6f5e4d3c-2b1a-4f0e-9d8c-7b6a59483726";
    let gone = team(&db.pool, gone_tenant, "infra").await;
    let _kept = team(&db.pool, kept_tenant, "ops").await;

    let edges = Arc::new(PgEdgeDaemonRepository::new(db.pool.clone()));
    let enrolment = EnrollEdgeService::new(
        edges.clone(),
        Arc::new(PgEnrollmentTokenRepository::new(db.pool.clone())),
        Arc::new(Transit),
        NODE_TOKEN_KEY.to_string(),
        ISSUER.to_string(),
    );
    let rotation = RotateEdgeKeyService::with_default_ttl(
        edges.clone(),
        Arc::new(Transit),
        NODE_TOKEN_KEY.to_string(),
    );
    let verifier = NodeEnvelopeVerifier::new(Arc::new(Transit), NODE_TOKEN_KEY.to_string());
    let keys = EdgeDaemonKeys(edges.clone());
    let issuer = IssueEnrollmentToken::new(
        Arc::new(Transit),
        ISSUER.to_string(),
        "controller.example:443".to_string(),
        NODE_TOKEN_KEY.to_string(),
    );
    let mut tokens = Vec::new();
    for tenant in [gone_tenant, kept_tenant, gone_tenant, gone_tenant] {
        let tenant = TenantId::new(tenant.to_string()).unwrap();
        let issued = issuer
            .issue(&tenant, "a host", None, &MachineChoice::default())
            .await
            .expect("issue an enrolment token");
        tokens.push(issued.token.expose().to_string());
    }

    let theirs = Host::enrol(&enrolment, &tokens[0], gone_tenant, 3).await;
    let other = Host::enrol(&enrolment, &tokens[1], kept_tenant, 5).await;
    for host in [&theirs, &other] {
        verifier
            .open(&host.hello(), &keys)
            .await
            .expect("an enrolled host connects");
    }

    PgTeamRepository::new(db.pool.clone())
        .delete(&gone)
        .await
        .expect("delete the team");

    // The token itself is blacklisted, and the host's next connection and
    // renewal are refused.
    assert!(edges
        .is_token_blacklisted(&theirs.node, &node_token_id(&theirs.token))
        .await
        .unwrap());
    assert!(matches!(
        verifier.open(&theirs.hello(), &keys).await,
        Err(EnvelopeError::UnknownNode)
    ));
    assert!(rotation.rotate(theirs.renewal()).await.is_err());

    // The team's unused enrolment tokens enrol nothing: not a new host, and
    // not the one that was there.
    let new_node = NodeId::new();
    let late = [(&tokens[2], new_node), (&tokens[3], theirs.node)];
    for (enrolment_token, node) in late {
        let public_key = theirs.key.verifying_key().to_bytes().to_vec();
        let enrolled = enrolment
            .enroll(
                enrolment_token,
                node,
                public_key,
                EdgeCapabilities::default(),
            )
            .await;
        assert!(enrolled.is_err(), "a deleted team enrols no host");
    }
    assert!(edges.edge_status(&new_node).await.unwrap().is_none());
    assert!(revoked(&edges, &theirs.node).await);

    // Another team's host connects and renews as before.
    assert!(!edges
        .is_token_blacklisted(&other.node, &node_token_id(&other.token))
        .await
        .unwrap());
    verifier
        .open(&other.hello(), &keys)
        .await
        .expect("another team's host still connects");
    rotation
        .rotate(other.renewal())
        .await
        .expect("another team's host still renews its token");

    db.remove().await;
}

/// DEC-97 clause 7 (CLAUSE-1041): deleting a per-user tenant revokes its
/// edges exactly as deleting a team does.
#[tokio::test]
async fn deleting_a_user_tenant_revokes_its_edges() {
    use aegis_orchestrator_core::domain::repository::TenantRepository;
    use aegis_orchestrator_core::domain::tenancy::TenantStatus;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let gone_tenant = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
    let kept_tenant = "u-0a1b2c3d4e5f40718293a4b5c6d7e8f9";
    for t in [gone_tenant, kept_tenant] {
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, 'User', 'zaru-consumer', 'tenant-zaru-consumer')",
        )
        .bind(t)
        .execute(&db.pool)
        .await
        .expect("insert a user tenant");
    }
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let mine = edge_of(gone_tenant);
    let other = edge_of(kept_tenant);
    for e in [&mine, &other] {
        edges.upsert(e).await.expect("enroll an edge");
    }

    PostgresTenantRepository::new(db.pool.clone())
        .update_status(
            &aegis_orchestrator_core::domain::tenant::TenantId::from_string(gone_tenant).unwrap(),
            &TenantStatus::Deleted,
        )
        .await
        .expect("delete the user tenant");

    assert!(
        revoked(&edges, &mine.node_id).await,
        "a deleted user tenant's edge must be revoked"
    );
    assert_eq!(edge_rows(&db.pool, gone_tenant).await, 1, "the row is kept");
    assert!(enrolled(&edges, &other.node_id).await);
    // And nothing enrols under it afterwards.
    assert!(edges.upsert(&edge_of(gone_tenant)).await.is_err());

    db.remove().await;
}

/// DEC-117 clause 4 (CLAUSE-933): revoking an edge marks it Revoked, keeps its
/// row and blacklists every token issued to it; a revoked edge cannot rotate.
#[tokio::test]
async fn revoking_an_edge_marks_it_revoked_and_blacklists_its_tokens() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = "t-3c2b1a09-8f7e-4d6c-b5a4-938271605f4e";
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of(tenant);
    let other = edge_of(tenant);
    for e in [&edge, &other] {
        edges.upsert(e).await.expect("enroll an edge");
    }
    let until = Utc::now() + chrono::Duration::hours(1);

    edges.revoke(&edge.node_id, until).await.expect("revoke");

    assert!(revoked(&edges, &edge.node_id).await);
    assert_eq!(edge_rows(&db.pool, tenant).await, 2, "the row is kept");
    let listed = edges
        .list_by_tenant(&TenantId::new(tenant.to_string()).unwrap())
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].node_id, other.node_id);
    assert!(enrolled(&edges, &other.node_id).await);
    assert!(
        edges
            .rotate_key(&edge.node_id, &[7; 32], &[8; 32], "a-token", until)
            .await
            .is_err(),
        "a revoked edge cannot rotate its key"
    );

    db.remove().await;
}

/// zaru ITEM-907: a machine's record names who had its token issued for as
/// long as it is enrolled by that token: a new key keeps it, the next
/// enrollment replaces it, also by nobody known, and a revocation ends it.
#[tokio::test]
async fn a_machine_names_who_enrolled_it_until_it_is_revoked_or_enrolled_again() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of("t-2f1e0d9c-8b7a-4655-9443-3221100ffeed");
    let by = |caller: &str| TokenIssuedBy {
        caller: caller.to_string(),
        door: "seal_session".to_string(),
    };
    let (first, second) = (by("person-1"), by("person-2"));
    let until = Utc::now() + chrono::Duration::hours(1);

    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), None);
    edges
        .enroll(&edge, Some(&first), false)
        .await
        .expect("enroll");
    edges
        .rotate_key(&edge.node_id, &[7; 32], &[8; 32], "a-token", until)
        .await
        .expect("rotate");
    edges
        .update_display_name(&edge.node_id, "person-2")
        .await
        .expect("rename");
    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), Some(first));

    edges
        .enroll(&edge, Some(&second), false)
        .await
        .expect("enroll");
    assert_eq!(
        edges.enrolled_by(&edge.node_id).await.unwrap(),
        Some(second.clone())
    );
    edges.enroll(&edge, None, false).await.expect("enroll");
    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), None);

    edges
        .enroll(&edge, Some(&second), false)
        .await
        .expect("enroll");
    edges.revoke(&edge.node_id, until).await.expect("revoke");
    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), None);

    db.remove().await;
}

/// DEC-117 clause 10: a machine runs builds for as long as it is enrolled by a
/// token made for that. What the host reports and a new key change nothing; a
/// revocation ends it, and so does an enrollment by a token without it.
#[tokio::test]
async fn a_machine_runs_builds_while_it_is_enrolled_by_a_token_made_for_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let mut edge = edge_of("t-6c5d4e3f-2a1b-4c0d-9e8f-7a6b5c4d3e2f");
    edge.capabilities.tags = vec!["linux".into()];
    let until = Utc::now() + chrono::Duration::hours(1);

    assert!(!edges.runs_builds(&edge.node_id).await.unwrap());
    edges.enroll(&edge, None, false).await.expect("enroll");
    let mut reported = edge.capabilities.clone();
    reported.local_tools = vec!["runner".into()];
    edges
        .update_capabilities(&edge.node_id, &reported)
        .await
        .expect("the host's report");
    assert!(
        !edges.runs_builds(&edge.node_id).await.unwrap(),
        "a host does not register itself for builds"
    );

    edges.enroll(&edge, None, true).await.expect("enroll");
    edges
        .rotate_key(&edge.node_id, &[7; 32], &[8; 32], "a-token", until)
        .await
        .expect("rotate");
    assert!(edges.runs_builds(&edge.node_id).await.unwrap());
    let retagged = edges.update_tags(&edge.node_id, &["release".into()]).await;
    assert!(retagged.is_err(), "its labels are its enrollment's");
    let stored = edges.get(&edge.node_id).await.unwrap().unwrap();
    assert_eq!(stored.capabilities.tags, ["linux"]);

    edges.revoke(&edge.node_id, until).await.expect("revoke");
    assert!(!edges.runs_builds(&edge.node_id).await.unwrap());
    let kept: bool = sqlx::query_scalar("SELECT runs_builds FROM edge_daemons WHERE node_id = $1")
        .bind(edge.node_id.0)
        .fetch_one(&db.pool)
        .await
        .expect("the revoked row");
    assert!(!kept, "a revocation ends it in the row too");

    let next = edge_of(edge.tenant_id.as_str());
    edges.enroll(&next, None, true).await.expect("enroll");
    assert!(edges.runs_builds(&next.node_id).await.unwrap());
    edges.enroll(&next, None, false).await.expect("enroll");
    assert!(!edges.runs_builds(&next.node_id).await.unwrap());

    db.remove().await;
}

/// Return once `count` statements on this database wait for a lock.
async fn waiting_for_a_lock(pool: &PgPool, count: i64) {
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .expect("read what waits");
        if waiting >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("fewer than {count} statements wait for a lock");
}

/// `edge` as it is enrolled by the key of the byte `key`.
fn with_key(edge: &EdgeDaemon, key: u8) -> EdgeDaemon {
    EdgeDaemon {
        public_key: vec![key; 32],
        ..edge.clone()
    }
}

/// A group `name` of the edge's workspace that pins it and one other node.
async fn pinning(pool: &PgPool, edge: &EdgeDaemon, name: &str) -> EdgeGroup {
    let group = EdgeGroup {
        id: EdgeGroupId::new(),
        tenant_id: edge.tenant_id.clone(),
        name: name.to_string(),
        selector: EdgeSelector::default(),
        pinned_members: vec![edge.node_id, NodeId::new()],
        created_by: "person-1".to_string(),
        created_at: Utc::now(),
    };
    let groups = PgEdgeGroupRepository::new(pool.clone());
    groups.create(&group).await.expect("store a group");
    group
}

/// The members that `group` pins now.
async fn pinned(pool: &PgPool, group: &EdgeGroup) -> Vec<NodeId> {
    let groups = PgEdgeGroupRepository::new(pool.clone());
    let read = groups.get(&group.id).await.expect("read the group");
    read.expect("the group").pinned_members
}

/// DEC-117 clause 10: a node id stays with its key when the enrolled machine or
/// the next one is for builds. The same key enrolls again.
#[tokio::test]
async fn a_machine_that_runs_builds_keeps_its_node() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    for (runs, next_runs) in [(true, true), (true, false), (false, true)] {
        let said = format!("runs builds: {runs}, then {next_runs}");
        let edge = edge_of("t-4d5e6f7a-8b9c-4d0e-9f2a-3b4c5d6e7f80");
        edges.enroll(&edge, None, runs).await.expect("enroll");
        edges.enroll(&edge, None, runs).await.expect("enroll again");
        let group = pinning(&db.pool, &edge, &said).await;

        let next = with_key(&edge, 9);
        let refused = edges.enroll(&next, None, next_runs).await;
        let refused = refused.expect_err(&said).to_string();
        assert!(refused.contains("Revoke it"), "{said}: {refused}");
        let stored = edges.get(&edge.node_id).await.unwrap().expect("the edge");
        assert_eq!(stored.public_key, edge.public_key, "{said}");
        assert_eq!(edges.runs_builds(&edge.node_id).await.unwrap(), runs);
        assert_eq!(pinned(&db.pool, &group).await, group.pinned_members);
    }
    db.remove().await;
}

/// DEC-117 clause 18: a machine that runs no builds may take a new key. It is
/// then in no group of its workspace until somebody pins it; the group's other
/// members and another workspace's group stay as they are.
#[tokio::test]
async fn a_pin_ends_when_its_node_is_enrolled_with_another_key() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of("t-5e6f7a8b-9c0d-4e1f-8a3b-4c5d6e7f8091");
    edges.enroll(&edge, None, false).await.expect("enroll");
    let group = pinning(&db.pool, &edge, "builders").await;
    let mut elsewhere = edge.clone();
    elsewhere.tenant_id = TenantId::new("t-6f7a8b9c-0d1e-4f2a-9b4c-5d6e7f8091a2").unwrap();
    let elsewhere = pinning(&db.pool, &elsewhere, "builders").await;

    edges.enroll(&edge, None, false).await.expect("enroll");
    assert_eq!(pinned(&db.pool, &group).await, group.pinned_members);

    let next = with_key(&edge, 9);
    edges.enroll(&next, None, false).await.expect("enroll");
    assert_eq!(pinned(&db.pool, &group).await, group.pinned_members[1..]);
    assert_eq!(pinned(&db.pool, &elsewhere).await, elsewhere.pinned_members);

    db.remove().await;
}

/// DEC-117 clause 4: a revocation ends the node id. No key enrolls under it
/// again, in its workspace or in another, and the node stays revoked.
#[tokio::test]
async fn a_revoked_node_is_enrolled_by_no_key() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let until = Utc::now() + chrono::Duration::hours(1);
    for runs in [false, true] {
        let edge = edge_of("t-0d1e2f3a-4b5c-4d6e-8f8a-91a2b3c4d5e6");
        let mut elsewhere = edge.clone();
        elsewhere.tenant_id = TenantId::new("t-1e2f3a4b-5c6d-4e7f-9a9b-a2b3c4d5e6f7").unwrap();
        edges.enroll(&edge, None, runs).await.expect("enroll");
        edges.revoke(&edge.node_id, until).await.expect("revoke");

        for again in [&edge, &with_key(&edge, 8), &elsewhere] {
            let said = format!(
                "runs builds: {runs}, in {} with key {}",
                again.tenant_id.as_str(),
                again.public_key[0]
            );
            let refused = edges.enroll(again, None, runs).await;
            let refused = refused.expect_err(&said).to_string();
            assert!(refused.contains("key was revoked"), "{said}: {refused}");
            assert!(revoked(&edges, &edge.node_id).await, "{said}");
        }
    }
    db.remove().await;
}

/// Two first enrollments of one node take turns: the second sees the first,
/// although that was not committed yet when the second began.
#[tokio::test]
async fn two_first_enrollments_of_one_node_take_turns() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    for (runs, next_runs) in [(true, true), (true, false), (false, true)] {
        let said = format!("runs builds: {runs}, then {next_runs}");
        let edge = edge_of("t-8b9c0d1e-2f3a-4b4c-9d6e-7f8091a2b3c4");
        let next = with_key(&edge, 9);
        // A first enrollment writes its row and then this table, so it stops
        // between the two.
        let mut hold = db.pool.begin().await.expect("begin");
        sqlx::query("LOCK TABLE edge_groups IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await
            .expect("hold the table");
        let second = async {
            waiting_for_a_lock(&db.pool, 1).await;
            edges.enroll(&next, None, next_runs).await
        };
        let release = async {
            waiting_for_a_lock(&db.pool, 2).await;
            hold.commit().await.expect("let the table go");
        };
        let (first, second, ()) = tokio::join!(edges.enroll(&edge, None, runs), second, release);

        first.expect(&said);
        let refused = second.expect_err(&said).to_string();
        assert!(refused.contains("another key"), "{said}: {refused}");
        let stored = edges.get(&edge.node_id).await.unwrap().expect("the edge");
        assert_eq!(stored.public_key, edge.public_key, "{said}");
    }
    db.remove().await;
}

/// DEC-117 clause 6: a rotation replaces the key that signed it. When the edge
/// has got another key since the rotation read it, that one stays.
#[tokio::test]
async fn a_rotation_replaces_only_the_key_that_signed_it() {
    use aegis_orchestrator::commands::edge::grpc::{build_rotate_request, generate_signing_key};
    use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;
    use aegis_orchestrator_core::infrastructure::secrets_manager::TestSecretStore;
    use std::sync::Arc;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = Arc::new(PgEdgeDaemonRepository::new(db.pool.clone()));
    let (old, new) = (generate_signing_key(), generate_signing_key());
    let mut edge = edge_of("t-9c0d1e2f-3a4b-4c5d-8e7f-8091a2b3c4d5");
    edge.public_key = old.verifying_key().to_bytes().to_vec();
    edges.enroll(&edge, None, false).await.expect("enroll");
    let rotations = RotateEdgeKeyService::with_default_ttl(
        edges.clone(),
        Arc::new(TestSecretStore::new()),
        "transit/keys/test".to_string(),
    );
    let node = edge.node_id.0.to_string();
    let request = build_rotate_request(&old, &new, &node, "").expect("a request");

    // The rotation reads the old key, and waits to write until this has.
    let mut other = db.pool.begin().await.expect("begin");
    sqlx::query("UPDATE edge_daemons SET public_key = $1 WHERE node_id = $2")
        .bind(vec![9u8; 32])
        .bind(edge.node_id.0)
        .execute(&mut *other)
        .await
        .expect("another key");
    let release = async {
        waiting_for_a_lock(&db.pool, 1).await;
        other.commit().await.expect("commit the other key");
    };
    let (rotated, ()) = tokio::join!(rotations.rotate(request), release);

    let stored = edges.get(&edge.node_id).await.unwrap().expect("the edge");
    assert_eq!(stored.public_key, vec![9u8; 32]);
    let refused = rotated.map(|_| ()).expect_err("the rotation").to_string();
    assert!(refused.contains("refusing the key rotation"), "{refused}");

    db.remove().await;
}

/// An edge of `tenant` that runs containers.
fn runner_of(tenant: &str) -> EdgeDaemon {
    let mut edge = edge_of(tenant);
    edge.capabilities.local_tools = vec!["runner".into()];
    edge
}

/// The machines that a run for the group `builders` of `tenant` may be placed
/// on now, or why there is none.
async fn builders_of(pool: &PgPool, tenant: &TenantId) -> Result<Vec<NodeId>, String> {
    use aegis_orchestrator_core::application::edge::run_placement::EdgeRunners;
    use aegis_orchestrator_core::domain::runner_choice::run_on;
    use aegis_orchestrator_core::infrastructure::edge::EdgeConnectionRegistry;
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
    use std::sync::Arc;

    let workflow = WorkflowParser::parse_yaml(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      placement: edge
      edge: { group: builders }
      name: check
      image: "docker.io/library/busybox:1"
      command: ["true"]
      transitions: []
"#,
    )
    .expect("the manifest parses");
    let on = run_on(&workflow.spec, None).unwrap().expect("a runner");
    let runners = EdgeRunners::new(
        Arc::new(PgEdgeDaemonRepository::new(pool.clone())),
        Arc::new(PgEdgeGroupRepository::new(pool.clone())),
        EdgeConnectionRegistry::new(),
    );
    let found = runners.matching(tenant, &workflow, &on).await;
    let found = found.map_err(|none| none.why())?;
    Ok(found.iter().map(|edge| edge.node_id).collect())
}

/// DEC-117 clause 18: a machine for builds that a group pins takes the group's
/// runs, also after it enrolled again and after another key was refused.
#[tokio::test]
async fn a_pinned_machine_for_builds_keeps_its_place_in_its_group() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = runner_of("t-1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d");
    edges.enroll(&edge, None, true).await.expect("enroll");
    pinning(&db.pool, &edge, "builders").await;
    edges.enroll(&edge, None, true).await.expect("enroll again");
    let refused = edges.enroll(&with_key(&edge, 9), None, true).await;
    assert!(refused.is_err());

    let found = builders_of(&db.pool, &edge.tenant_id).await;
    assert_eq!(found, Ok(vec![edge.node_id]));
    db.remove().await;
}

/// DEC-117 clause 18: a node that is enrolled with another key takes no run of
/// the group that pinned it, also once it is for builds.
#[tokio::test]
async fn a_node_with_another_key_has_no_place_in_its_group() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = runner_of("t-2b3c4d5e-6f7a-4b8c-9d0e-1f2a3b4c5d6e");
    edges.enroll(&edge, None, false).await.expect("enroll");
    pinning(&db.pool, &edge, "builders").await;
    let next = with_key(&edge, 9);
    edges.enroll(&next, None, false).await.expect("enroll");
    edges.enroll(&next, None, true).await.expect("for builds");

    let refused = builders_of(&db.pool, &edge.tenant_id).await;
    let refused = refused.expect_err("no machine");
    assert!(refused.contains("registered for builds"), "{refused}");
    db.remove().await;
}

/// DEC-117 clauses 4 and 18: a machine that was revoked takes no run of the
/// group that pins it.
#[tokio::test]
async fn a_revoked_machine_has_no_place_in_its_group() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = runner_of("t-3c4d5e6f-7a8b-4c9d-8e1f-2a3b4c5d6e7f");
    edges.enroll(&edge, None, true).await.expect("enroll");
    pinning(&db.pool, &edge, "builders").await;
    let found = builders_of(&db.pool, &edge.tenant_id).await;
    assert_eq!(found, Ok(vec![edge.node_id]));

    let until = Utc::now() + chrono::Duration::hours(1);
    edges.revoke(&edge.node_id, until).await.expect("revoke");
    let refused = builders_of(&db.pool, &edge.tenant_id).await;
    let refused = refused.expect_err("no machine");
    assert!(refused.contains("registered for builds"), "{refused}");
    db.remove().await;
}

/// A change that sends a group's stored name back does not undo a rename made
/// meanwhile, also where that name could not be given today.
#[tokio::test]
async fn a_name_sent_back_undoes_no_rename() {
    use aegis_orchestrator_core::application::edge::manage_groups::ManageGroupsService;
    use std::sync::Arc;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let edge = edge_of("t-4d5e6f7a-8b9c-4d0e-9f2a-3b4c5d6e7f81");
    let group = pinning(&db.pool, &edge, "our  builders").await;
    let groups = PgEdgeGroupRepository::new(db.pool.clone());
    let groups = ManageGroupsService::new(Arc::new(groups));

    // The change reads the group, and waits to write until this has.
    let mut other = db.pool.begin().await.expect("begin");
    sqlx::query("UPDATE edge_groups SET name = 'builders' WHERE id = $1")
        .bind(group.id.0)
        .execute(&mut *other)
        .await
        .expect("rename the group");
    let release = async {
        waiting_for_a_lock(&db.pool, 1).await;
        other.commit().await.expect("commit the rename");
    };
    let linux = EdgeSelector {
        os: Some("linux".into()),
        ..EdgeSelector::default()
    };
    let name = Some(group.name.clone());
    let change = groups.amend(&edge.tenant_id, group.id, name, Some(linux.clone()), None);
    let (changed, ()) = tokio::join!(change, release);

    let changed = changed.expect("change the selector");
    let stored = groups.get(&edge.tenant_id, group.id).await;
    let stored = stored.expect("read the group");
    for (what, group) in [("answered", changed), ("stored", stored)] {
        assert_eq!(group.name, "builders", "{what}");
        assert_eq!(group.selector, linux, "{what}");
    }
    db.remove().await;
}

/// DEC-117 clause 18: one read names the machines of a workspace that are
/// registered for builds: none of another workspace, none enrolled without
/// that, and none that is revoked.
#[tokio::test]
async fn one_read_names_the_machines_registered_for_builds() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let ours = "t-7d6e5f40-3b2c-4d1e-8f90-8b7c6d5e4f30";
    let theirs = "t-8e7f6051-4c3d-4e2f-9fa1-9c8d7e6f5041";
    let (one, two, revoked) = (edge_of(ours), edge_of(ours), edge_of(ours));
    let (plain, other) = (edge_of(ours), edge_of(theirs));
    for (edge, runs_builds) in [
        (&one, true),
        (&two, true),
        (&revoked, true),
        (&plain, false),
        (&other, true),
    ] {
        let enrolled = edges.enroll(edge, None, runs_builds).await;
        enrolled.expect("enroll");
    }
    let until = Utc::now() + chrono::Duration::hours(1);
    edges.revoke(&revoked.node_id, until).await.expect("revoke");

    for (edge, expected) in [(&one, vec![&one, &two]), (&other, vec![&other])] {
        let read = edges.registered_for_builds(&edge.tenant_id).await.unwrap();
        assert_eq!(read.len(), expected.len());
        assert!(expected.iter().all(|edge| read.contains(&edge.node_id)));
    }
    db.remove().await;
}

/// Two workspaces may each have a group of one name, and a row that cannot be
/// read does not keep another group of its workspace from being read.
#[tokio::test]
async fn a_group_is_read_by_its_workspace_and_name_alone() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let ours = edge_of("t-9f807162-5d4e-4f30-8ab2-0d9e8f706152");
    let theirs = edge_of("t-a0918273-6e5f-4041-9bc3-1e0f90817263");
    let builders = pinning(&db.pool, &ours, "builders").await;
    let elsewhere = pinning(&db.pool, &theirs, "builders").await;
    let broken = pinning(&db.pool, &ours, "broken").await;
    sqlx::query("UPDATE edge_groups SET selector_json = '\"none\"' WHERE id = $1")
        .bind(broken.id.0)
        .execute(&db.pool)
        .await
        .expect("break a row");

    let groups = PgEdgeGroupRepository::new(db.pool.clone());
    let (ours, theirs) = (&ours.tenant_id, &theirs.tenant_id);
    for (tenant, expected) in [(ours, &builders), (theirs, &elsewhere)] {
        let read = groups.get_by_name(tenant, "builders").await.unwrap();
        assert_eq!(read.map(|group| group.id), Some(expected.id));
    }
    assert!(groups.get_by_name(ours, "broken").await.is_err());
    let none = groups.get_by_name(theirs, "broken").await.unwrap();
    assert!(none.is_none());
    let none = groups.get_by_name(ours, "Builders").await.unwrap();
    assert!(none.is_none());
    db.remove().await;
}

/// Returns once `count` statements on this database wait for a lock, or `task`
/// is over.
async fn until_waiting<T>(pool: &PgPool, count: i64, task: &tokio::task::JoinHandle<T>) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .expect("read what waits");
        if task.is_finished() || waiting >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the statement neither ended nor waited for a lock");
}

/// What `task` answers, which must be over soon after nothing holds it up.
async fn ended<T>(task: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(20), task)
        .await
        .expect("neither side holds up the other")
        .expect("the task ran")
}

/// DEC-111 clause 8: a delete that starts while a host is being enrolled
/// under the team takes that host too.
#[tokio::test]
async fn a_delete_during_an_enrolment_revokes_the_enrolled_edge() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = "t-1a2b3c4d-5e6f-4708-91a2-b3c4d5e6f708";
    let id = team(&db.pool, tenant, "infra").await;
    let edge = edge_of(tenant);
    // A first enrolment writes its edge and then this table, so it stops
    // between the two.
    let mut held = db.pool.begin().await.expect("begin");
    sqlx::query("LOCK TABLE edge_groups IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .expect("hold the table");

    let (store, enrolled) = (PgEdgeDaemonRepository::new(db.pool.clone()), edge.clone());
    let enrolment = tokio::spawn(async move { store.upsert(&enrolled).await });
    until_waiting(&db.pool, 1, &enrolment).await;
    assert!(!enrolment.is_finished(), "the enrolment is under way");

    let teams = PgTeamRepository::new(db.pool.clone());
    let delete = tokio::spawn(async move { teams.delete(&id).await });
    until_waiting(&db.pool, 2, &delete).await;
    held.rollback().await.expect("let the table go");

    ended(enrolment).await.expect("the enrolment came first");
    ended(delete).await.expect("delete the team");
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    assert!(revoked(&edges, &edge.node_id).await);

    db.remove().await;
}

/// DEC-111 clause 8: an enrolment that starts while its team is being deleted
/// enrols nothing.
#[tokio::test]
async fn an_enrolment_during_a_delete_enrols_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = "t-8f7e6d5c-4b3a-4291-8071-f6e5d4c3b2a1";
    let id = team(&db.pool, tenant, "infra").await;
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let there = edge_of(tenant);
    edges.upsert(&there).await.expect("enroll an edge");
    // The delete writes this entry as it revokes the team's edge, and waits
    // for whoever holds it.
    let entry = format!("node:{}", there.node_id.0);
    sqlx::query(
        "INSERT INTO edge_token_blacklist (token_id, node_id, expires_at) \
         VALUES ($1, $2, NOW() + INTERVAL '1 hour')",
    )
    .bind(&entry)
    .bind(there.node_id.0)
    .execute(&db.pool)
    .await
    .expect("insert the entry");
    let mut held = db.pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM edge_token_blacklist WHERE token_id = $1 FOR UPDATE")
        .bind(&entry)
        .execute(&mut *held)
        .await
        .expect("hold the entry");

    let teams = PgTeamRepository::new(db.pool.clone());
    let delete = tokio::spawn(async move { teams.delete(&id).await });
    until_waiting(&db.pool, 1, &delete).await;
    assert!(!delete.is_finished(), "the delete is under way");

    let late = edge_of(tenant);
    let (store, enrolled) = (PgEdgeDaemonRepository::new(db.pool.clone()), late.clone());
    let enrolment = tokio::spawn(async move { store.upsert(&enrolled).await });
    until_waiting(&db.pool, 2, &enrolment).await;
    held.rollback().await.expect("let go of the entry");

    ended(delete).await.expect("delete the team");
    assert!(ended(enrolment).await.is_err(), "the delete came first");
    assert!(edges.edge_status(&late.node_id).await.unwrap().is_none());
    assert!(revoked(&edges, &there.node_id).await);

    db.remove().await;
}

/// DEC-117 clause 6 (CLAUSE-935): a rotation replaces the key and blacklists
/// the token it was presented with until that token expires, and no other.
#[tokio::test]
async fn rotating_a_key_blacklists_the_presented_token_only() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of("t-7a6b5c4d-3e2f-4a1b-9c8d-7e6f5a4b3c2d");
    edges.upsert(&edge).await.expect("enroll an edge");

    edges
        .rotate_key(
            &edge.node_id,
            &[7; 32],
            &[9; 32],
            "old-token",
            Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .expect("rotate");

    let stored = edges.get(&edge.node_id).await.unwrap().unwrap();
    assert_eq!(stored.public_key, vec![9u8; 32]);
    assert!(edges
        .is_token_blacklisted(&edge.node_id, "old-token")
        .await
        .unwrap());
    assert!(!edges
        .is_token_blacklisted(&edge.node_id, "new-token")
        .await
        .unwrap());
    assert_eq!(
        edges.edge_status(&edge.node_id).await.unwrap(),
        Some(EdgeStatus::Enrolled)
    );
    // An entry past its token's expiry refuses nothing.
    edges
        .rotate_key(
            &edge.node_id,
            &[9; 32],
            &[9; 32],
            "expired-token",
            Utc::now() - chrono::Duration::seconds(1),
        )
        .await
        .expect("rotate");
    assert!(!edges
        .is_token_blacklisted(&edge.node_id, "expired-token")
        .await
        .unwrap());

    db.remove().await;
}
