// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workload identity registry (AEGIS ADR-164 W1, W2; migration 091)
//! against a real PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: each change writes its record and one `admin_audit_log` row
//! carrying the whole record before and after; a binding put moves its
//! revision on by one; an issuer is unique per tenant by its `iss` and
//! reaches no other tenant; an issuer with bindings is not deleted; and the
//! table checks refuse a token life outside 60 to 900 seconds.

use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::workload_identity::{
    BindingSpec, IssuerKind, IssuerSpec, RegistryStatus, WorkloadIdentityRepository,
    GITHUB_ACTIONS_ISSUER,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity::PostgresWorkloadIdentityRepository;
use serde_json::{json, Value};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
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
        let name = format!("aegis_wi_{}", Uuid::new_v4().simple());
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

    /// The audit rows of the registry, oldest first.
    async fn audit(&self) -> Vec<(String, String, String, Option<Value>, Option<Value>)> {
        sqlx::query(
            "SELECT actor_id, action, target_resource, before_state, after_state \
             FROM admin_audit_log WHERE action LIKE 'identity.%' ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get("actor_id"),
                r.get("action"),
                r.get("target_resource"),
                r.get("before_state"),
                r.get("after_state"),
            )
        })
        .collect()
    }
}

fn team() -> TenantId {
    TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
}

fn github(tenant: &TenantId) -> IssuerSpec {
    IssuerSpec {
        name: "github-actions".into(),
        issuer: GITHUB_ACTIONS_ISSUER.into(),
        jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
        kind: IssuerKind::Github,
        audience: format!("https://api.test.example/tenants/{}", tenant.as_str()),
        algorithms: vec!["RS256".into()],
        max_token_lifetime_seconds: 3600,
        run_url_template: None,
        status: RegistryStatus::Active,
    }
}

fn deploy_binding(paths: Value) -> BindingSpec {
    serde_json::from_value(json!({
        "name": "deploy",
        "claim_matches": {
            "repository_id": "812345678",
            "repository_owner_id": "98765432",
            "environment": "production",
        },
        "profile": Uuid::new_v4(),
        "security_context": "zaru-pro",
        "vault_paths": paths,
    }))
    .unwrap()
}

#[tokio::test]
async fn each_change_is_written_with_one_audit_row_carrying_both_states() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresWorkloadIdentityRepository::new(db.pool.clone());
    let t = team();

    let first = repo.put_issuer(&t, &github(&t), "manager-1").await.unwrap();
    assert_eq!(first.before, None);
    let issuer = first.after.unwrap();
    let mut renamed = github(&t);
    renamed.name = "gha".into();
    let second = repo.put_issuer(&t, &renamed, "manager-2").await.unwrap();
    assert_eq!(second.before.as_ref().unwrap().spec.name, "github-actions");
    assert_eq!(
        second.after.as_ref().unwrap().id,
        issuer.id,
        "replaced in place"
    );
    assert_eq!(second.after.as_ref().unwrap().created_by, "manager-1");

    let b1 = repo
        .put_binding(
            &t,
            issuer.id,
            &deploy_binding(json!(["deploy/cf#token"])),
            "manager-1",
        )
        .await
        .unwrap();
    assert_eq!(b1.after.as_ref().unwrap().revision, 1);
    let b2 = repo
        .put_binding(&t, issuer.id, &deploy_binding(json!([])), "manager-1")
        .await
        .unwrap();
    assert_eq!(b2.after.as_ref().unwrap().revision, 2);
    let stored = repo
        .find_binding(&t, issuer.id, "deploy")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.spec.claim_matches["repository_id"], "812345678");

    let refused = repo
        .delete_issuer(&t, GITHUB_ACTIONS_ISSUER, "manager-1")
        .await;
    assert!(refused.is_err(), "an issuer with a binding was deleted");
    assert_eq!(repo.list_issuers(&t).await.unwrap().len(), 1);

    repo.delete_binding(&t, issuer.id, "deploy", "manager-1")
        .await
        .unwrap()
        .expect("deleted");
    repo.delete_issuer(&t, GITHUB_ACTIONS_ISSUER, "manager-1")
        .await
        .unwrap()
        .expect("deleted");

    let rows = db.audit().await;
    let actions: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(
        actions,
        [
            "identity.issuer_put",
            "identity.issuer_put",
            "identity.binding_put",
            "identity.binding_put",
            "identity.binding_deleted",
            "identity.issuer_deleted",
        ],
        "a refused delete wrote no row"
    );
    assert_eq!(rows[0].3, None);
    assert_eq!(rows[0].4.as_ref().unwrap()["issuer"], GITHUB_ACTIONS_ISSUER);
    assert_eq!(rows[1].0, "manager-2");
    assert_eq!(rows[1].3.as_ref().unwrap()["name"], "github-actions");
    assert_eq!(rows[1].4.as_ref().unwrap()["name"], "gha");
    assert_eq!(rows[1].2, format!("workload-identity-issuer:{}", issuer.id));
    let (before, after) = (rows[3].3.as_ref().unwrap(), rows[3].4.as_ref().unwrap());
    assert_eq!(before["revision"], 1);
    assert_eq!(before["vault_paths"], json!(["deploy/cf#token"]));
    assert_eq!(after["revision"], 2);
    assert_eq!(after["vault_paths"], json!([]));
    assert_eq!(rows[4].3.as_ref().unwrap()["revision"], 2);
    assert_eq!(rows[4].4, None);
    assert_eq!(rows[5].4, None);

    db.remove().await;
}

#[tokio::test]
async fn an_issuer_is_one_per_iss_in_its_own_tenant_and_reaches_no_other() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresWorkloadIdentityRepository::new(db.pool.clone());
    let (a, b) = (team(), TenantId::for_consumer_user("person-b").unwrap());
    let ia = repo
        .put_issuer(&a, &github(&a), "x")
        .await
        .unwrap()
        .after
        .unwrap();
    let ib = repo
        .put_issuer(&b, &github(&b), "y")
        .await
        .unwrap()
        .after
        .unwrap();
    assert_ne!(ia.id, ib.id);
    assert_eq!(repo.list_issuers(&a).await.unwrap().len(), 1);
    assert_eq!(repo.list_issuers(&b).await.unwrap()[0].id, ib.id);

    // A binding cannot be put under another tenant's issuer.
    let refused = repo
        .put_binding(&b, ia.id, &deploy_binding(json!([])), "y")
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(repo.list_bindings(&a).await.unwrap().is_empty());
    assert!(repo.list_bindings(&b).await.unwrap().is_empty());

    // The table refuses a token life outside 60 to 900 seconds.
    let refused = sqlx::query(
        "INSERT INTO workload_identity_bindings (id, issuer_id, tenant_id, name, claim_matches, \
         profile_id, security_context, token_ttl_seconds, created_by) \
         VALUES ($1, $2, $3, 'long', '{}', $4, 'c', 901, 'x')",
    )
    .bind(Uuid::new_v4())
    .bind(ia.id)
    .bind(a.as_str())
    .bind(Uuid::new_v4())
    .execute(&db.pool)
    .await;
    assert!(refused.is_err());

    db.remove().await;
}
