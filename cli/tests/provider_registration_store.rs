// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The provider registration store (AEGIS ADR-157 D11, the Update of
//! 2026-12-07) against a real PostgreSQL, with the migrations this binary
//! ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: migration 074 seeds the platform's Cloudflare registration
//! with the four kinds its generator supports, seen by every workspace; a
//! workspace's registration is seen by that workspace alone, and its name
//! may be reused by another; a registration is replaced in place; a
//! workspace removes only its own; a registration tells who wrote it last,
//! or that it is not known; a state stored before migration 074 still
//! validates against the seeded registration; and a state keeps the version
//! of its registration it was stored with, also one stored before
//! registrations had versions.

use std::sync::Arc;

use aegis_orchestrator_core::application::provider_state_service::{
    ProviderStateError, ProviderStateService,
};
use aegis_orchestrator_core::domain::provider_registration::{
    KindVia, ProviderRegistration, ProviderRegistrationRepository, ProviderRegistrationSpec,
    CLOUDFLARE_KINDS,
};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_provider_registration::PgProviderRegistrationRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_provider_state::PgProviderStateRepository;
use serde_json::json;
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
        let name = format!("aegis_providers_{}", Uuid::new_v4().simple());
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

fn tenant(n: &str) -> TenantId {
    TenantId::new(format!("t-{n}")).unwrap()
}

fn labels(server: &str) -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "gh-labels", "server": server,
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                    "read": "get_label", "create": "create_label" }],
    }))
    .unwrap()
}

/// Two members share the database: one holds the server, the other is told
/// who does; a hold that nobody renews ends by the database's clock.
#[tokio::test]
async fn one_apply_at_a_time_holds_a_providers_server() {
    use aegis_orchestrator_core::application::provider_apply_holds::{
        ApplyName, ProviderApplyHolds, Taken,
    };
    use aegis_orchestrator_core::infrastructure::repositories::postgres_provider_apply_holds::PgProviderApplyHolds;
    use std::time::Duration;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let (one, two) = (
        PgProviderApplyHolds::new(db.pool.clone()),
        PgProviderApplyHolds::new(db.pool.clone()),
    );
    let name = |state: &str| ApplyName {
        id: Uuid::new_v4(),
        state: state.into(),
        version: 3,
    };
    let (first, second) = (name("edge-lb"), name("dns"));
    let long = Duration::from_secs(60);
    let t = tenant("a");

    let taken = one.take(&t, "cloudflare", &first, long).await.unwrap();
    assert_eq!(taken, Taken::Yes);
    let refused = two.take(&t, "cloudflare", &second, long).await.unwrap();
    assert_eq!(refused, Taken::HeldBy(first.clone()));
    let elsewhere = two.take(&tenant("b"), "cloudflare", &second, long).await;
    assert_eq!(elsewhere.unwrap(), Taken::Yes);

    assert!(one.renew(&t, "cloudflare", first.id, long).await.unwrap());
    assert!(!two.renew(&t, "cloudflare", second.id, long).await.unwrap());
    two.release(&t, "cloudflare", second.id).await.unwrap();
    let still = two.take(&t, "cloudflare", &second, long).await.unwrap();
    assert_eq!(still, Taken::HeldBy(first.clone()), "only its own hold");

    let short = Duration::from_millis(200);
    assert!(one.renew(&t, "cloudflare", first.id, short).await.unwrap());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!one.renew(&t, "cloudflare", first.id, long).await.unwrap());
    let after = two.take(&t, "cloudflare", &second, long).await.unwrap();
    assert_eq!(after, Taken::Yes);
    db.remove().await;
}

#[tokio::test]
async fn the_platform_cloudflare_registration_maps_every_generated_kind() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    for t in ["a", "b"] {
        let cf = repo
            .get(&tenant(t), "cloudflare")
            .await
            .unwrap()
            .expect("the seeded registration");
        assert_eq!(cf.scope(), "platform");
        assert!(cf.tenant_id.is_none());
        assert_eq!(cf.spec.server, "cloudflare");
        assert_eq!(cf.spec.problems(), Vec::<String>::new());
        let kinds: Vec<&str> = cf.spec.kinds.iter().map(|k| k.kind.as_str()).collect();
        // Migration 074 seeds the Load Balancing and DNS kinds; 075 adds the
        // Workers and Pages kinds, 130 the zone's settings, 162 the D1
        // databases and R2 buckets, 197 the Spectrum applications, 200 the
        // notification policies, 202 the R2 buckets' lifecycle, 219 their lock,
        // 226 the container applications and 233 the KV namespaces and their
        // entries, so every kind the generator writes is offered.
        assert_eq!(
            kinds,
            [
                "dns_record",
                "lb_monitor",
                "lb_pool",
                "load_balancer",
                "worker_route",
                "worker_domain",
                "worker_settings",
                "pages_project",
                "pages_domain",
                "zone_setting",
                "d1_database",
                "r2_bucket",
                "spectrum_application",
                "notification_policy",
                "r2_bucket_lifecycle",
                "r2_bucket_lock",
                "container_application",
                "kv_namespace",
                "kv_entry"
            ]
        );
        assert_eq!(kinds, CLOUDFLARE_KINDS);
        for k in &cf.spec.kinds {
            assert_eq!(
                k.via,
                KindVia::Code {
                    tool: "execute".into(),
                    generator: "cloudflare".into()
                }
            );
        }
    }
    // Running the migrations again changes nothing.
    MIGRATOR.run(&db.pool).await.expect("idempotent");
    let names: Vec<String> = repo
        .list(&tenant("a"))
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.spec.name)
        .collect();
    for name in ["cloudflare", "github"] {
        assert_eq!(names.iter().filter(|n| *n == name).count(), 1, "{names:?}");
    }
    db.remove().await;
}

/// What the row holds is checked in `github_provider_registration.rs`.
#[tokio::test]
async fn the_platform_github_registration_is_offered_to_every_workspace() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    for t in ["a", "b"] {
        let github = repo
            .get(&tenant(t), "github")
            .await
            .unwrap()
            .expect("the seeded registration");
        assert_eq!(github.scope(), "platform");
        assert_eq!(github.spec.connection.as_deref(), Some("github-app"));
        assert_eq!(github.spec.problems(), Vec::<String>::new());
    }
    db.remove().await;
}

#[tokio::test]
async fn a_workspace_registration_is_its_own_and_replaced_in_place() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let (a, b) = (tenant("a"), tenant("b"));
    let before = repo.get(&a, "cloudflare").await.unwrap().unwrap();
    let saved = repo
        .upsert(&a, &labels("github-aaaa1111"), "alice")
        .await
        .unwrap();
    assert_eq!(saved.scope(), "workspace");
    assert_eq!(saved.tenant_id.as_ref(), Some(&a));
    assert!(repo.get(&b, "gh-labels").await.unwrap().is_none());
    // The same name in another workspace is another registration.
    repo.upsert(&b, &labels("github-bbbb2222"), "bob")
        .await
        .unwrap();
    let replaced = repo
        .upsert(&a, &labels("github-cccc3333"), "alice")
        .await
        .unwrap();
    assert_eq!(replaced.id, saved.id);
    // Each write is its registration's next version, and no other's.
    let version = |r: &ProviderRegistration| serde_json::to_value(r).unwrap()["version"].clone();
    assert_eq!((version(&saved), version(&replaced)), (json!(1), json!(2)));
    for (tenant, stands) in [(&a, 2), (&b, 1)] {
        let read = repo.get(tenant, "gh-labels").await.unwrap().unwrap();
        assert_eq!(version(&read), stands);
    }
    // A migration that changes the platform's registration raises its version.
    let after = repo.get(&a, "cloudflare").await.unwrap().unwrap();
    assert_eq!(version(&after), version(&before));
    assert_eq!(
        repo.get(&a, "gh-labels")
            .await
            .unwrap()
            .unwrap()
            .spec
            .server,
        "github-cccc3333"
    );
    assert_eq!(
        repo.get(&b, "gh-labels")
            .await
            .unwrap()
            .unwrap()
            .spec
            .server,
        "github-bbbb2222"
    );
    let names: Vec<(String, &str)> = repo
        .list(&a)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.spec.name.clone(), r.scope()))
        .collect();
    // The platform's first, then the workspace's one.
    let (own, platform) = names.split_last().expect("registrations");
    assert_eq!(own, &("gh-labels".to_string(), "workspace"));
    assert!(platform.iter().all(|(_, scope)| *scope == "platform"));
    assert!(platform.iter().any(|(name, _)| name == "cloudflare"));
    assert!(!repo.remove(&a, "cloudflare").await.unwrap());
    assert!(repo.remove(&a, "gh-labels").await.unwrap());
    assert!(repo.get(&a, "gh-labels").await.unwrap().is_none());
    assert!(repo.get(&b, "gh-labels").await.unwrap().is_some());
    db.remove().await;
}

/// Who wrote `r` last, or null when it is not known.
fn last_writer(r: &ProviderRegistration) -> serde_json::Value {
    serde_json::to_value(r).unwrap()["updated_by"].clone()
}

#[tokio::test]
async fn a_registration_tells_who_wrote_it_last() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let a = tenant("a");
    let saved = repo
        .upsert(&a, &labels("github-aaaa1111"), "alice")
        .await
        .unwrap();
    assert_eq!(last_writer(&saved), "alice");
    let replaced = repo
        .upsert(&a, &labels("github-cccc3333"), "carol")
        .await
        .unwrap();
    assert_eq!(replaced.created_by, "alice");
    assert_eq!(last_writer(&replaced), "carol");
    let read = repo.get(&a, "gh-labels").await.unwrap().unwrap();
    assert_eq!(last_writer(&read), "carol");

    // A server of the release before replaces it and does not say who did.
    sqlx::query(
        "UPDATE provider_registrations SET server = 'github-dddd4444', updated_at = now() \
         WHERE tenant_id = $1 AND name = 'gh-labels'",
    )
    .bind(a.as_str())
    .execute(&db.pool)
    .await
    .unwrap();
    let read = repo.get(&a, "gh-labels").await.unwrap().unwrap();
    assert_eq!(read.spec.server, "github-dddd4444");
    assert!(last_writer(&read).is_null(), "{}", last_writer(&read));

    let replaced = repo
        .upsert(&a, &labels("github-aaaa1111"), "alice")
        .await
        .unwrap();
    assert_eq!(last_writer(&replaced), "alice");
    db.remove().await;
}

/// A registration stored before the column was there and never replaced was
/// last written by who created it; of a replaced one it is not known.
#[tokio::test]
async fn the_last_writer_of_an_older_registration_is_told_only_when_it_is_known() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let a = tenant("a");
    for (name, minutes) in [("untouched", 0.0_f64), ("replaced", 1.0)] {
        sqlx::query(
            "INSERT INTO provider_registrations \
             (id, tenant_id, name, server, kinds, created_by, created_at, updated_at) \
             VALUES ($1, $2, $3, 'github-aaaa1111', '[]'::jsonb, 'alice', now(), \
             now() + $4::float8 * interval '1 minute')",
        )
        .bind(Uuid::new_v4())
        .bind(a.as_str())
        .bind(name)
        .bind(minutes)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let migration = MIGRATOR
        .iter()
        .find(|m| m.sql.contains("updated_by_at"))
        .expect("the migration that adds who wrote a registration last");
    // Running it again changes nothing.
    for _ in 0..2 {
        sqlx::raw_sql(&migration.sql)
            .execute(&db.pool)
            .await
            .unwrap();
        let untouched = repo.get(&a, "untouched").await.unwrap().unwrap();
        assert_eq!(last_writer(&untouched), "alice");
        let replaced = repo.get(&a, "replaced").await.unwrap().unwrap();
        assert!(last_writer(&replaced).is_null());
    }
    db.remove().await;
}

/// A platform registration keeps the connection it names, and no row of a
/// workspace can hold one, however it was written (AEGIS DEC-157 c44).
#[tokio::test]
async fn only_a_platform_row_names_a_connection() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let insert = "INSERT INTO provider_registrations \
                  (id, tenant_id, name, server, kinds, created_by, connection) \
                  VALUES ($1, $2, 'hosting', '', '[]'::jsonb, 'test', 'hosting')";
    sqlx::query(insert)
        .bind(Uuid::new_v4())
        .bind(None::<String>)
        .execute(&db.pool)
        .await
        .expect("a platform row");
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let stored = repo.get(&tenant("a"), "hosting").await.unwrap().unwrap();
    assert_eq!(stored.spec.connection.as_deref(), Some("hosting"));
    assert!(sqlx::query(insert)
        .bind(Uuid::new_v4())
        .bind(Some("t-a"))
        .execute(&db.pool)
        .await
        .is_err());
    db.remove().await;
}

/// A person's yes to a registration's read tools: one stands per person and
/// registration, only the person takes it back, and it ends with the
/// registration and with the person's membership, for good
/// (aegis-architecture ITEM-522). Each act has its audit row.
#[tokio::test]
async fn a_confirmation_of_reads_ends_with_what_it_was_given_for() {
    use aegis_orchestrator_core::domain::provider_read_confirmation::{
        OwnServer, ReadConfirmation, ReadConfirmationRepository, ReadGrant,
    };
    use aegis_orchestrator_core::domain::team::{
        Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
    };
    use aegis_orchestrator_core::domain::tenancy::TenantTier;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_provider_read_confirmation::PgReadConfirmationRepository;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_team::{
        PgMembershipRepository, PgTeamRepository,
    };

    let Some(db) = TestDb::create().await else {
        return;
    };
    let registrations = PgProviderRegistrationRepository::new(db.pool.clone());
    let confirmations = PgReadConfirmationRepository::new(db.pool.clone());
    let teams = PgTeamRepository::new(db.pool.clone());
    let members = PgMembershipRepository::new(db.pool.clone());

    let team = Team::provision("Infra".into(), "alice".into(), TenantTier::Business).unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(team.tenant_id.as_str())
    .execute(&db.pool)
    .await
    .unwrap();
    teams.save(&team).await.unwrap();
    let t = team.tenant_id.clone();
    for (sub, role) in [
        ("alice", MembershipRole::Owner),
        ("bob", MembershipRole::Member),
    ] {
        members
            .save(&Membership::new_active(team.id, sub.into(), role))
            .await
            .unwrap();
    }
    let registration = registrations
        .upsert(&t, &labels("gh-ab12cd34"), "alice")
        .await
        .unwrap();
    let own = OwnServer {
        binding_id: Uuid::from_u128(2),
        label: "Work".into(),
        address: "https://mcp.example.com/".into(),
        template: None,
        secret_replaced_at: None,
    };
    let grant = ReadGrant::of(&registration, own).unwrap();
    let yes = |sub: &str| ReadConfirmation::new(&t, sub, &grant, Uuid::from_u128(7));
    let of = registration.id;
    let stands = |sub: &'static str| {
        let (confirmations, t) = (&confirmations, &t);
        async move { confirmations.find(t, sub, of).await.unwrap().map(|c| c.id) }
    };

    // The later yes of one person stands alone.
    let (first, second, bobs) = (yes("alice"), yes("alice"), yes("bob"));
    for c in [&first, &second, &bobs] {
        confirmations.confirm(c).await.unwrap();
    }
    assert_eq!(stands("alice").await, Some(second.id));
    assert_eq!(stands("bob").await, Some(bobs.id));
    assert_eq!(
        confirmations
            .list_for_user(&t, "alice")
            .await
            .unwrap()
            .len(),
        1
    );

    // Another person, and another workspace, take nothing back.
    assert!(!confirmations.withdraw(&t, "bob", second.id).await.unwrap());
    let elsewhere = tenant("elsewhere");
    assert!(!confirmations
        .withdraw(&elsewhere, "alice", second.id)
        .await
        .unwrap());
    assert!(confirmations
        .withdraw(&t, "alice", second.id)
        .await
        .unwrap());
    assert!(!confirmations
        .withdraw(&t, "alice", second.id)
        .await
        .unwrap());
    assert_eq!(stands("alice").await, None);

    // Leaving ends it, and coming back does not bring it back.
    members.revoke(&team.id, "bob").await.unwrap();
    assert_eq!(stands("bob").await, None);
    members
        .save(&Membership::new_active(
            team.id,
            "bob".into(),
            MembershipRole::Member,
        ))
        .await
        .unwrap();
    assert_eq!(stands("bob").await, None);

    // A call is recorded with the confirmation it was made under, and a
    // removed registration takes its confirmations with it.
    let last = yes("alice");
    confirmations.confirm(&last).await.unwrap();
    confirmations.record_call(&last, "get_label").await.unwrap();
    confirmations
        .end_for_registration(registration.id, "alice")
        .await
        .unwrap();
    assert_eq!(stands("alice").await, None);
    assert!(registrations.remove(&t, "gh-labels").await.unwrap());

    let acts: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, after_state->>'confirmation_id' FROM admin_audit_log \
         WHERE action LIKE 'provider.reads.%'",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    for (c, action) in [
        (&first, "provider.reads.confirmed"),
        (&first, "provider.reads.ended"),
        (&second, "provider.reads.confirmed"),
        (&second, "provider.reads.ended"),
        (&bobs, "provider.reads.confirmed"),
        (&bobs, "provider.reads.ended"),
        (&last, "provider.reads.confirmed"),
        (&last, "provider.reads.called"),
        (&last, "provider.reads.ended"),
    ] {
        let found = acts
            .iter()
            .filter(|(a, id)| a == action && *id == c.id.to_string())
            .count();
        assert_eq!(found, 1, "{action} of {}", c.id);
    }
    assert_eq!(acts.len(), 9);
    db.remove().await;
}

/// An apply is recorded once, for its tenant, person, state, version and calls
/// alone.
#[tokio::test]
async fn an_apply_is_recorded_for_exactly_its_version_and_calls() {
    use aegis_orchestrator_core::domain::provider_state::ProviderStateRepository;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderStateRepository::new(db.pool.clone());
    let (a, b) = (tenant("a"), tenant("b"));
    for _ in 0..2 {
        repo.record_apply(&a, "alice", "dns", 3, "calls-1")
            .await
            .unwrap();
    }
    for (tenant, person, name, version, calls, applied) in [
        (&a, "alice", "dns", 3, "calls-1", true),
        (&a, "bob", "dns", 3, "calls-1", false),
        (&a, "alice", "dns", 3, "calls-2", false),
        (&a, "alice", "dns", 4, "calls-1", false),
        (&a, "alice", "web", 3, "calls-1", false),
        (&b, "alice", "dns", 3, "calls-1", false),
    ] {
        let was = repo.was_applied(tenant, person, name, version, calls).await;
        assert_eq!(was.unwrap(), applied, "{person} {name} {version} {calls}");
    }
    db.remove().await;
}

const LABELS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: repo-labels }
spec:
  provider: gh-labels
  resources:
    - { id: bug, kind: label, owner: acme, repo: web, name: bug }
"#;

fn service_on(db: &TestDb) -> ProviderStateService {
    ProviderStateService::new(
        Arc::new(PgProviderStateRepository::new(db.pool.clone())),
        Arc::new(PgProviderRegistrationRepository::new(db.pool.clone())),
    )
}

/// The server an apply of the active state `name` is made on.
async fn server_of(svc: &ProviderStateService, t: &TenantId, name: &str) -> String {
    let state = svc.get(t, name).await.unwrap();
    svc.calls(t, &state, None, false).await.unwrap().0
}

/// Whoever writes the next version of a registration, the store or a statement
/// that names none, a stored state keeps its own.
#[tokio::test]
async fn a_state_keeps_the_version_of_its_registration() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (svc, a) = (service_on(&db), tenant("a"));
    for server in ["github-aaaa1111", "github-bbbb2222"] {
        svc.save_provider(&a, labels(server), "alice")
            .await
            .unwrap();
        if server == "github-aaaa1111" {
            svc.register(&a, LABELS, "alice").await.unwrap();
        }
    }
    assert_eq!(server_of(&svc, &a, "repo-labels").await, "github-aaaa1111");

    // As a migration changes a row.
    sqlx::query(
        "UPDATE provider_registrations SET server = 'github-cccc3333', updated_at = now() \
         WHERE tenant_id = $1 AND name = 'gh-labels'",
    )
    .bind(a.as_str())
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(svc.get_provider(&a, "gh-labels").await.unwrap().version, 3);
    assert_eq!(server_of(&svc, &a, "repo-labels").await, "github-aaaa1111");
    svc.register(&a, LABELS, "alice").await.unwrap();
    assert_eq!(server_of(&svc, &a, "repo-labels").await, "github-cccc3333");

    // A kept version that is not what the state was stored with is not used.
    sqlx::query(
        "UPDATE provider_registration_versions SET server = 'github-dddd4444' \
         WHERE tenant_id = $1 AND version = 3",
    )
    .bind(a.as_str())
    .execute(&db.pool)
    .await
    .unwrap();
    let state = svc.get(&a, "repo-labels").await.unwrap();
    let refused = svc.calls(&a, &state, None, false).await;
    assert!(
        matches!(refused, Err(ProviderStateError::Conflict(_))),
        "{refused:?}"
    );

    // A removed registration is used by nothing, and its versions are kept.
    svc.archive(&a, "repo-labels").await.unwrap();
    svc.remove_provider(&a, "gh-labels").await.unwrap();
    let first = svc.version(&a, "repo-labels", 1).await.unwrap();
    let refused = svc.calls(&a, &first, None, false).await;
    assert!(
        matches!(refused, Err(ProviderStateError::NotFound(_))),
        "{refused:?}"
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_registration_versions WHERE tenant_id = $1",
    )
    .bind(a.as_str())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(kept, 3);
    db.remove().await;
}

/// A state row as a release that knows of no versions writes it.
async fn insert_older_state(db: &TestDb, t: &TenantId, name: &str, provider: &str, yaml: &str) {
    sqlx::query(
        "INSERT INTO provider_states \
         (id, tenant_id, name, version, status, manifest_yaml, spec, created_by) \
         VALUES ($1, $2, $3, 1, 'active', $4, $5, 'alice')",
    )
    .bind(Uuid::new_v4())
    .bind(t.as_str())
    .bind(name)
    .bind(yaml)
    .bind(json!({ "provider": provider, "resources": [] }))
    .execute(&db.pool)
    .await
    .unwrap();
}

/// What was stored before registrations had versions: each registration becomes
/// version 1, each state is pinned to its own as it stands, and none is lost.
#[tokio::test]
async fn a_state_stored_before_registrations_had_versions_is_pinned() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    // The tables as they were.
    sqlx::raw_sql(
        "DROP TRIGGER provider_states_pin_registration ON provider_states; \
         DROP TRIGGER provider_registrations_next_version ON provider_registrations; \
         DROP TRIGGER provider_registrations_keep_version ON provider_registrations; \
         DROP TABLE provider_registration_versions; \
         ALTER TABLE provider_states DROP COLUMN registration_id, \
             DROP COLUMN registration_version, DROP COLUMN registration_sha256; \
         ALTER TABLE provider_registrations DROP COLUMN version;",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (a, b) = (tenant("a"), tenant("b"));
    for (t, server) in [(&a, "github-aaaa1111"), (&b, "github-bbbb2222")] {
        let kinds = serde_json::to_value(labels(server).kinds).unwrap();
        sqlx::query(
            "INSERT INTO provider_registrations (id, tenant_id, name, server, kinds, created_by) \
             VALUES ($1, $2, 'gh-labels', $3, $4, 'alice')",
        )
        .bind(Uuid::new_v4())
        .bind(t.as_str())
        .bind(server)
        .bind(kinds)
        .execute(&db.pool)
        .await
        .unwrap();
        insert_older_state(&db, t, "repo-labels", "gh-labels", LABELS).await;
    }
    let gone = LABELS.replace("gh-labels", "gone");
    insert_older_state(&db, &a, "gone", "gone", &gone).await;

    // Running them again changes nothing.
    for _ in 0..2 {
        for part in [
            "ADD COLUMN IF NOT EXISTS version INTEGER",
            "provider_registration_versions",
        ] {
            let migration = MIGRATOR
                .iter()
                .find(|m| m.sql.contains(part))
                .unwrap_or_else(|| panic!("the migration with {part}"));
            sqlx::raw_sql(&migration.sql)
                .execute(&db.pool)
                .await
                .unwrap();
        }
    }

    let svc = service_on(&db);
    assert_eq!(svc.get_provider(&a, "gh-labels").await.unwrap().version, 1);
    for (t, server) in [(&a, "github-aaaa1111"), (&b, "github-bbbb2222")] {
        svc.save_provider(t, labels("github-cccc3333"), "alice")
            .await
            .unwrap();
        assert_eq!(server_of(&svc, t, "repo-labels").await, server);
    }
    // One with no registration is kept, and refused when it is used.
    let state = svc.get(&a, "gone").await.unwrap();
    assert_eq!(state.manifest_yaml, gone);
    let refused = svc.calls(&a, &state, None, false).await;
    assert!(
        matches!(refused, Err(ProviderStateError::NotFound(_))),
        "{refused:?}"
    );

    // A server of the release before goes on writing rows without a pin.
    let later = LABELS.replace("repo-labels", "later");
    insert_older_state(&db, &a, "later", "gh-labels", &later).await;
    assert_eq!(server_of(&svc, &a, "later").await, "github-cccc3333");
    db.remove().await;
}

/// A Cloudflare state as stored before migration 074 still validates and
/// plans, through the seeded registration, with no change to its row.
#[tokio::test]
async fn a_stored_cloudflare_state_resolves_through_the_seeded_registration() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = ProviderStateService::new(
        Arc::new(PgProviderStateRepository::new(db.pool.clone())),
        Arc::new(PgProviderRegistrationRepository::new(db.pool.clone())),
    );
    let a = tenant("a");
    let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zaru-dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }
"#;
    let state = svc.register(&a, yaml, "alice").await.unwrap();
    let (server, calls) = svc.calls(&a, &state, Some("alice"), true).await.unwrap();
    assert_eq!(server, "cloudflare");
    assert_eq!(calls.len(), 1);
    db.remove().await;
}
