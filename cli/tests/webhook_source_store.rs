// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where a webhook source's secret is kept (migration 183; aegis-architecture
//! ITEM-644), against a real PostgreSQL with the migrations this binary
//! ships:
//!
//! - each registration keeps its secret at a place of its own, so a source
//!   deleted and registered again under its name keeps its new secret;
//! - a value the vault writes late at an old place is deleted;
//! - a source stored before the migration keeps its secret where it is;
//! - a row is stored or deleted only as it was read.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::vault_delete_outbox::{VaultDeleteDrain, LATE_WRITE};
use aegis_orchestrator_core::application::webhook_source_service::{
    secret_path, OldSecrets, WebhookSourceService,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::schedule::ScheduleOwner;
use aegis_orchestrator_core::domain::secrets::{SecretStore, SensitiveString};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::webhook_source::{
    WebhookSource, WebhookSourceRepository, WebhookSourceSpec,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_delete_queue::PgVaultDeleteQueue;
use aegis_orchestrator_core::infrastructure::repositories::postgres_webhook_source::PgWebhookSourceRepository;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::presentation::webhook_guard::WebhookSecretProvider;
use chrono::{DateTime, Utc};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The migration that gives a source's secret a place of its own.
const VERSION: i64 = 183;

const REALM: &str = "tenant-zaru-consumer/kv";
const DAVE: &str = "1d2e0000-0000-4000-8000-00000000da5e";
const EVE: &str = "3e4f0000-0000-4000-8000-000000000e5e";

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

fn person(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: true,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: TenantId::for_consumer_user(sub).unwrap(),
        },
    }
}

fn spec() -> WebhookSourceSpec {
    serde_json::from_value(serde_json::json!({ "workflow": "ci" })).unwrap()
}

fn value(text: &str) -> HashMap<String, SensitiveString> {
    HashMap::from([("secret".to_string(), SensitiveString::new(text))])
}

fn minutes_from_now(minutes: i64) -> DateTime<Utc> {
    Utc::now() + chrono::Duration::minutes(minutes)
}

/// Dave's own workspace, its sources and its vault.
struct World {
    server: PgPool,
    name: String,
    pool: PgPool,
    tenant: TenantId,
    vault: Arc<TestSecretStore>,
    sources: Arc<PgWebhookSourceRepository>,
    service: WebhookSourceService,
    drain: VaultDeleteDrain,
}

impl World {
    /// With every migration before [`VERSION`].
    async fn before_the_migration() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_webhook_sources_{}", Uuid::new_v4().simple());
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
        for migration in MIGRATOR.iter().filter(|m| m.version < VERSION) {
            sqlx::raw_sql(&migration.sql)
                .execute(&pool)
                .await
                .unwrap_or_else(|e| panic!("migration {}: {e}", migration.version));
        }
        let vault = Arc::new(TestSecretStore::new());
        let sources = Arc::new(PgWebhookSourceRepository::new(pool.clone()));
        let secrets = Arc::new(SecretsManager::from_store(
            vault.clone(),
            Arc::new(EventBus::new(64)),
        ));
        let service = WebhookSourceService::new(sources.clone(), secrets);
        let drain = VaultDeleteDrain::new(
            vault.clone(),
            Arc::new(PgVaultDeleteQueue::new(pool.clone())),
            "node-b",
        );
        Some(Self {
            server,
            name,
            pool,
            tenant: TenantId::for_consumer_user(DAVE).unwrap(),
            vault,
            sources,
            service,
            drain,
        })
    }

    async fn migrate(&self) {
        for migration in MIGRATOR.iter().filter(|m| m.version >= VERSION) {
            sqlx::raw_sql(&migration.sql)
                .execute(&self.pool)
                .await
                .unwrap_or_else(|e| panic!("migration {}: {e}", migration.version));
        }
    }

    async fn create() -> Option<Self> {
        let world = Self::before_the_migration().await?;
        world.migrate().await;
        Some(world)
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    /// Dave registers `gh`: the row, and the secret where one was made.
    async fn register(&self) -> (WebhookSource, Option<String>) {
        self.service
            .register(&self.tenant, "gh", spec(), &person(DAVE))
            .await
            .expect("Dave registers gh")
    }

    fn place(&self, source: &WebhookSource) -> String {
        secret_path(&self.tenant, &source.name, source.secret_id)
            .path()
            .to_string()
    }

    /// What the vault itself holds at `path`, past every cache.
    async fn held(&self, path: &str) -> Option<String> {
        let fields = self.vault.read(REALM, path).await.ok()?;
        fields.get("secret").map(|s| s.expose().to_string())
    }

    /// The current secret a delivery to `gh` is verified with.
    async fn verifies_with(&self) -> Option<String> {
        let now = Utc::now().timestamp();
        let secrets = self.service.active_secrets(&self.tenant, "gh", now).await;
        let current = secrets.into_iter().next()?;
        Some(String::from_utf8(current.secret).unwrap())
    }

    async fn owed(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pending_vault_deletes")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Dave's source `gh` with a new secret place, as `register` builds it.
    async fn prepared(&self) -> WebhookSource {
        let id = Uuid::new_v4();
        self.sources
            .prepare_secret(&self.tenant, "gh", id, minutes_from_now(10))
            .await
            .unwrap();
        WebhookSource {
            tenant_id: self.tenant.clone(),
            name: "gh".to_string(),
            spec: spec(),
            owner: ScheduleOwner::from_identity(&person(DAVE)).unwrap(),
            created_by: DAVE.to_string(),
            created_at: Utc::now(),
            secret_id: Some(id),
        }
    }
}

#[tokio::test]
async fn a_source_registered_again_under_its_name_keeps_its_new_secret() {
    let Some(w) = World::create().await else {
        return;
    };
    let (first, _) = w.register().await;
    // The vault could not be reached: only the row is gone, and the delete of
    // the secret is owed.
    assert!(w.sources.delete(&first).await.unwrap());
    assert!(w.held(&w.place(&first)).await.is_some());

    let (second, secret) = w.register().await;
    let secret = secret.expect("a new source's secret");
    assert_ne!(w.place(&first), w.place(&second));
    for minutes in [1, 11, 12, 60] {
        w.drain.drain_once(minutes_from_now(minutes)).await.unwrap();
        assert_eq!(w.held(&w.place(&first)).await, None);
        assert_eq!(w.held(&w.place(&second)).await.as_ref(), Some(&secret));
    }
    assert_eq!(w.verifies_with().await, Some(secret));
    assert_eq!(w.owed().await, 0);
    w.remove().await;
}

#[tokio::test]
async fn a_secret_written_late_for_a_deleted_source_is_deleted() {
    let Some(w) = World::create().await else {
        return;
    };
    let (source, _) = w.register().await;
    let place = w.place(&source);
    w.service
        .delete(&w.tenant, "gh", &person(DAVE))
        .await
        .expect("Dave deletes it");
    w.drain.drain_once(minutes_from_now(1)).await.unwrap();
    assert_eq!(w.held(&place).await, None);

    // A rotation was under way, and the vault made its write late.
    w.vault.write(REALM, &place, value("late")).await.unwrap();
    let after = Utc::now() + chrono::Duration::from_std(LATE_WRITE).unwrap();
    w.drain.drain_once(after).await.unwrap();
    assert_eq!(w.held(&place).await, None);
    w.drain.drain_once(minutes_from_now(30)).await.unwrap();
    assert_eq!(w.owed().await, 0);
    w.remove().await;
}

/// Nobody enters a secret again: the source verifies with the one it had,
/// also after its owner changes or rotates it.
#[tokio::test]
async fn a_source_stored_before_the_migration_keeps_verifying() {
    let Some(w) = World::before_the_migration().await else {
        return;
    };
    let owner = ScheduleOwner::from_identity(&person(DAVE)).unwrap();
    sqlx::query(
        "INSERT INTO webhook_sources (tenant_id, name, spec, owner, created_by) \
         VALUES ($1, 'gh', $2, $3, $4)",
    )
    .bind(w.tenant.as_str())
    .bind(serde_json::to_value(spec()).unwrap())
    .bind(serde_json::to_value(owner).unwrap())
    .bind(DAVE)
    .execute(&w.pool)
    .await
    .unwrap();
    let place = format!("users/{}/webhooks/gh", w.tenant.as_str());
    w.vault.write(REALM, &place, value("first")).await.unwrap();

    w.migrate().await;

    assert_eq!(w.verifies_with().await.as_deref(), Some("first"));
    let (kept, answered) = w.register().await;
    assert_eq!((kept.secret_id, answered), (None, None));
    assert_eq!(w.verifies_with().await.as_deref(), Some("first"));

    let rotated = w
        .service
        .rotate_secret(&w.tenant, "gh", &person(DAVE), OldSecrets::KeepForGrace)
        .await
        .expect("Dave rotates it")
        .secret;
    assert_eq!(w.held(&place).await.as_ref(), Some(&rotated));
    assert_eq!(w.verifies_with().await, Some(rotated));
    assert_eq!(w.owed().await, 0);

    // Deleted, it leaves nothing, and its name can be used again at once.
    w.service
        .delete(&w.tenant, "gh", &person(DAVE))
        .await
        .expect("Dave deletes it");
    let (again, secret) = w.register().await;
    assert!(again.secret_id.is_some());
    w.drain.drain_once(minutes_from_now(1)).await.unwrap();
    assert_eq!(w.held(&place).await, None);
    assert_eq!(w.verifies_with().await, secret);
    w.remove().await;
}

/// Eve registered it in Dave's workspace; he takes it over.
#[tokio::test]
async fn a_new_owners_secret_has_another_place_and_the_old_one_is_deleted() {
    let Some(w) = World::create().await else {
        return;
    };
    let mut eves = w.prepared().await;
    eves.owner = ScheduleOwner::from_identity(&person(EVE)).unwrap();
    let old = w.place(&eves);
    w.vault.write(REALM, &old, value("eves")).await.unwrap();
    assert!(w.sources.save(&eves, None).await.unwrap());
    assert_eq!(w.verifies_with().await.as_deref(), Some("eves"));

    let (daves, secret) = w.register().await;
    assert_eq!(daves.owner.sub, DAVE);
    assert!(secret.is_some());
    assert_eq!(w.verifies_with().await, secret);
    w.drain.drain_once(minutes_from_now(1)).await.unwrap();
    assert_eq!(w.held(&old).await, None);
    assert_eq!(w.held(&w.place(&daves)).await, secret);
    w.remove().await;
}

#[tokio::test]
async fn a_row_is_stored_and_deleted_only_as_it_was_read() {
    let Some(w) = World::create().await else {
        return;
    };
    // Two first registrations at once: one is stored.
    let (one, other) = (w.prepared().await, w.prepared().await);
    assert!(w.sources.save(&one, None).await.unwrap());
    assert!(!w.sources.save(&other, None).await.unwrap());

    // Two changes over the same read: one is stored.
    let (next, late) = (w.prepared().await, w.prepared().await);
    assert!(w.sources.save(&next, Some(&one)).await.unwrap());
    assert!(!w.sources.save(&late, Some(&one)).await.unwrap());
    assert!(!w.sources.save(&one, Some(&one)).await.unwrap());
    assert!(!w.sources.delete(&one).await.unwrap());
    let stored = w.sources.get(&w.tenant, "gh").await.unwrap().unwrap();
    assert_eq!(stored.secret_id, next.secret_id);

    assert!(w.sources.delete(&next).await.unwrap());
    // A change of a source that was deleted meanwhile does not bring it back.
    assert!(!w.sources.save(&next, Some(&next)).await.unwrap());
    assert!(w.sources.get(&w.tenant, "gh").await.unwrap().is_none());
    w.remove().await;
}

/// The node ended, or the row was not stored, after the vault had the secret.
#[tokio::test]
async fn a_secret_whose_source_is_never_stored_is_deleted() {
    let Some(w) = World::create().await else {
        return;
    };
    let source = w.prepared().await;
    let place = w.place(&source);
    w.vault.write(REALM, &place, value("unused")).await.unwrap();

    w.drain.drain_once(minutes_from_now(1)).await.unwrap();
    assert!(w.held(&place).await.is_some(), "deleted while registering");
    w.drain.drain_once(minutes_from_now(11)).await.unwrap();
    assert_eq!(w.held(&place).await, None);
    assert!(
        !w.sources.save(&source, None).await.unwrap(),
        "stored a source whose secret is gone"
    );
    assert!(w.sources.get(&w.tenant, "gh").await.unwrap().is_none());
    w.remove().await;
}
