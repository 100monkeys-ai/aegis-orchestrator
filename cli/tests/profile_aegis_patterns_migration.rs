// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Migration 084 (P1, least permissions) against a real PostgreSQL, with
//! the migrations this binary ships.
//!
//! Before P1 a profile's empty `tools` meant every tool its bindings'
//! families offer; after it, the empty list allows nothing. 084 gives each
//! stored profile whose list is empty the `<family>.*` of its active
//! bindings, derived as `ProfileService::active_families` derives them, in
//! binding order, and records each change in `admin_audit_log`. It then
//! strips every `aegis.` pattern, since every profile now governs the
//! `aegis` family. The migrator applies it once, so a profile saved `[]`
//! afterwards (with `confirm_none`) stays `[]` across restarts.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use serde_json::{json, Value};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The migration under test.
const VERSION: i64 = 84;

/// The audit actor of the fill.
const FILL_ACTOR: &str = "aegis-system:profile-tools-fill";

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
    /// A database holding every migration before 084 (`before`), or every
    /// migration, applied by the daemon's own migrator.
    async fn create(before: bool) -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_profile_aegis_{}", Uuid::new_v4().simple());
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
        if before {
            for migration in MIGRATOR.iter().filter(|m| m.version < VERSION) {
                sqlx::raw_sql(&migration.sql)
                    .execute(&pool)
                    .await
                    .unwrap_or_else(|e| panic!("migration {}: {e}", migration.version));
            }
        } else {
            apply_migrations(&pool)
                .await
                .expect("apply every migration");
        }
        Some(Self { server, name, pool })
    }

    /// 084 and every migration after it.
    async fn migrate_from_084(&self) {
        for migration in MIGRATOR.iter().filter(|m| m.version >= VERSION) {
            sqlx::raw_sql(&migration.sql)
                .execute(&self.pool)
                .await
                .unwrap_or_else(|e| panic!("migration {}: {e}", migration.version));
        }
    }

    /// 084 alone, once more. A migration after it need not run twice: the
    /// migrator applies each one once.
    async fn run_084_again(&self) {
        let migration = MIGRATOR
            .iter()
            .find(|m| m.version == VERSION)
            .expect("084 is shipped");
        sqlx::raw_sql(&migration.sql)
            .execute(&self.pool)
            .await
            .unwrap_or_else(|e| panic!("migration {} again: {e}", migration.version));
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// A person whose personal tenant is `u-` and their id without hyphens.
const OWNER: &str = "5f0c2a1e-3b4d-4c6e-8f90-a1b2c3d4e5f6";
const OWNER_TENANT: &str = "u-5f0c2a1e3b4d4c6e8f90a1b2c3d4e5f6";
const OTHER: &str = "9e8d7c6b-5a49-4382-9170-6f5e4d3c2b1a";
const TEAM: &str = "t-team";

/// A stored binding; its settings as given (`None` for SQL NULL).
#[derive(Clone, Copy)]
struct Binding<'a> {
    owner: &'a str,
    tenant: &'a str,
    credential_type: &'a str,
    provider: &'a str,
    status: &'a str,
    scope: &'a str,
    mailbox: Option<&'a str>,
    calendar: Option<&'a str>,
}

fn binding<'a>(credential_type: &'a str, provider: &'a str) -> Binding<'a> {
    Binding {
        owner: OWNER,
        tenant: OWNER_TENANT,
        credential_type,
        provider,
        status: "active",
        scope: "personal",
        mailbox: None,
        calendar: None,
    }
}

const SETTINGS: &str = r#"{"address": "a@example.com"}"#;

async fn bind(pool: &PgPool, b: Binding<'_>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO credential_bindings (id, owner_user_id, tenant_id, credential_type, \
         provider, label, secret_path, scope, status, mailbox_settings, calendar_settings) \
         VALUES ($1, $2, $3, $4, $5, 'label', 'secret/path', $6, $7, $8::jsonb, $9::jsonb)",
    )
    .bind(id)
    .bind(b.owner)
    .bind(b.tenant)
    .bind(b.credential_type)
    .bind(b.provider)
    .bind(b.scope)
    .bind(b.status)
    .bind(b.mailbox)
    .bind(b.calendar)
    .execute(pool)
    .await
    .expect("a binding");
    id
}

/// A stored profile of `OWNER` in `tenant` over `bindings`, in order.
async fn profile(
    pool: &PgPool,
    tenant: &str,
    name: &str,
    tools: Value,
    bindings: &[Uuid],
    deleted: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO profiles (id, tenant_id, user_sub, name, tools, deleted_at) \
         VALUES ($1, $2, $3, $4, $5, CASE WHEN $6 THEN NOW() END)",
    )
    .bind(id)
    .bind(tenant)
    .bind(OWNER)
    .bind(name)
    .bind(tools)
    .bind(deleted)
    .execute(pool)
    .await
    .expect("a profile");
    for (position, binding) in bindings.iter().enumerate() {
        sqlx::query(
            "INSERT INTO profile_bindings (profile_id, binding_id, position) VALUES ($1, $2, $3)",
        )
        .bind(id)
        .bind(binding)
        .bind(position as i32)
        .execute(pool)
        .await
        .expect("a profile binding");
    }
    id
}

async fn tools_of(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query("SELECT tools FROM profiles WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the profile")
        .get("tools")
}

/// The fill's audit rows: `(target, actor, before, after)`, by target.
async fn audit_rows(pool: &PgPool) -> Vec<(String, String, Value, Value)> {
    sqlx::query(
        "SELECT target_resource, actor_id, before_state, after_state FROM admin_audit_log \
         WHERE action = 'profile.tools.changed' ORDER BY target_resource",
    )
    .fetch_all(pool)
    .await
    .expect("the audit")
    .into_iter()
    .map(|row| {
        (
            row.get("target_resource"),
            row.get("actor_id"),
            row.get("before_state"),
            row.get("after_state"),
        )
    })
    .collect()
}

/// 084 gives each empty list its active bindings' families as
/// `active_families` derives them (per binding `mail` for a mailbox, then
/// `calendar` for a calendar, then the provider, a legacy `custom:` prefix
/// read off; each family once, first where it occurs), never `aegis`; a
/// binding of another person, a revoked one and a mailbox setting of
/// `null` give nothing; the person's own personal binding counts in a team
/// profile. A profile with no active binding stays empty, an explicit list
/// is untouched, and so is a deleted profile. Every `aegis.` pattern is
/// stripped first, so a list the strip empties is filled too, and a second
/// run changes nothing. Each fill is audited as the system.
#[tokio::test]
async fn migration_084_gives_empty_lists_their_families_and_strips_aegis() {
    let Some(db) = TestDb::create(true).await else {
        return;
    };
    let pool = &db.pool;
    let forge = bind(pool, binding("secret", "carbon-forge")).await;
    let google = bind(
        pool,
        Binding {
            mailbox: Some(SETTINGS),
            calendar: Some(SETTINGS),
            ..binding("oauth2", "google")
        },
    )
    .await;
    let own = bind(pool, binding("secret", "acme-a1")).await;
    let legacy = bind(pool, binding("secret", "custom:stripe")).await;
    let aegis = bind(pool, binding("secret", "aegis")).await;
    let revoked = bind(
        pool,
        Binding {
            status: "revoked",
            ..binding("secret", "github")
        },
    )
    .await;
    let others = bind(
        pool,
        Binding {
            owner: OTHER,
            ..binding("secret", "linear")
        },
    )
    .await;
    let imap = bind(
        pool,
        Binding {
            mailbox: Some(SETTINGS),
            ..binding("mailbox", "imap")
        },
    )
    .await;
    let caldav = bind(
        pool,
        Binding {
            calendar: Some(SETTINGS),
            ..binding("calendar", "caldav")
        },
    )
    .await;
    let null_mailbox = bind(
        pool,
        Binding {
            mailbox: Some("null"),
            calendar: Some("{}"),
            ..binding("oauth2", "microsoft")
        },
    )
    .await;
    let team_binding = bind(
        pool,
        Binding {
            tenant: TEAM,
            scope: "team",
            ..binding("secret", "notion")
        },
    )
    .await;

    let all = profile(
        pool,
        OWNER_TENANT,
        "All",
        json!([]),
        &[
            forge,
            google,
            own,
            legacy,
            aegis,
            revoked,
            others,
            imap,
            caldav,
            null_mailbox,
        ],
        false,
    )
    .await;
    let in_team = profile(
        pool,
        TEAM,
        "Team",
        json!([]),
        &[google, team_binding],
        false,
    )
    .await;
    let bare = profile(pool, OWNER_TENANT, "Bare", json!([]), &[], false).await;
    let revoked_only = profile(pool, OWNER_TENANT, "Revoked", json!([]), &[revoked], false).await;
    let explicit = profile(
        pool,
        OWNER_TENANT,
        "Explicit",
        json!(["mail.reply"]),
        &[google],
        false,
    )
    .await;
    let mixed = profile(
        pool,
        OWNER_TENANT,
        "Mixed",
        json!(["mail.*", "aegis.host_state.apply", "github.*", "aegis.*"]),
        &[google],
        false,
    )
    .await;
    let only_aegis = profile(
        pool,
        OWNER_TENANT,
        "Only aegis",
        json!(["aegis.task.list"]),
        &[google],
        false,
    )
    .await;
    let deleted = profile(pool, OWNER_TENANT, "Deleted", json!([]), &[google], true).await;

    db.migrate_from_084().await;

    let expected_all = json!([
        "carbon-forge.*",
        "mail.*",
        "calendar.*",
        "google.*",
        "acme-a1.*",
        "stripe.*",
        "imap.*",
        "caldav.*",
        "microsoft.*",
    ]);
    let expected_team = json!(["mail.*", "calendar.*", "google.*", "notion.*"]);
    let expected_google = json!(["mail.*", "calendar.*", "google.*"]);
    let mut answers = Vec::new();
    for (name, id, expected) in [
        ("All", all, expected_all.clone()),
        ("Team", in_team, expected_team.clone()),
        ("Bare", bare, json!([])),
        ("Revoked", revoked_only, json!([])),
        ("Explicit", explicit, json!(["mail.reply"])),
        ("Mixed", mixed, json!(["mail.*", "github.*"])),
        ("Only aegis", only_aegis, expected_google.clone()),
        ("Deleted", deleted, json!([])),
    ] {
        let got = tools_of(pool, id).await;
        if got != expected {
            answers.push(format!("{name}: {got} (expected {expected})"));
        }
    }
    assert!(answers.is_empty(), "084 left:\n{}", answers.join("\n"));

    let mut expected_audit = vec![
        (
            format!("profile:{all}"),
            FILL_ACTOR.to_string(),
            json!({ "tools": [] }),
            json!({ "tools": expected_all, "tenant_id": OWNER_TENANT }),
        ),
        (
            format!("profile:{in_team}"),
            FILL_ACTOR.to_string(),
            json!({ "tools": [] }),
            json!({ "tools": expected_team, "tenant_id": TEAM }),
        ),
        (
            format!("profile:{only_aegis}"),
            FILL_ACTOR.to_string(),
            json!({ "tools": [] }),
            json!({ "tools": expected_google, "tenant_id": OWNER_TENANT }),
        ),
    ];
    expected_audit.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        audit_rows(pool).await,
        expected_audit,
        "084 did not audit exactly its fills"
    );

    // Run again, it changes nothing and audits nothing more.
    db.run_084_again().await;
    assert_eq!(tools_of(pool, all).await, expected_all);
    assert_eq!(audit_rows(pool).await.len(), 3);
    db.remove().await;
}

/// The shape of person 07993000's profile: its bindings in order give
/// their families in that order, per binding mail, then calendar, then the
/// provider.
#[tokio::test]
async fn the_07993000_shape_gives_its_families_in_binding_order() {
    let Some(db) = TestDb::create(true).await else {
        return;
    };
    let pool = &db.pool;
    let mut bindings = Vec::new();
    for b in [
        binding("secret", "carbon-forge"),
        binding("secret", "github"),
        Binding {
            mailbox: Some(SETTINGS),
            ..binding("oauth2", "google")
        },
        Binding {
            calendar: Some(SETTINGS),
            ..binding("oauth2", "google-calendar")
        },
        binding("secret", "hugging-face-d1e2f3a4"),
        binding("secret", "context7-d1e2f3a4"),
    ] {
        bindings.push(bind(pool, b).await);
    }
    let id = profile(pool, OWNER_TENANT, "Default", json!([]), &bindings, false).await;

    db.migrate_from_084().await;

    assert_eq!(
        tools_of(pool, id).await,
        json!([
            "carbon-forge.*",
            "github.*",
            "mail.*",
            "google.*",
            "calendar.*",
            "google-calendar.*",
            "hugging-face-d1e2f3a4.*",
            "context7-d1e2f3a4.*",
        ])
    );
    db.remove().await;
}

/// After 084, a profile saved `[]` (with `confirm_none`) allows nothing, and
/// stays `[]` across restarts: the migrator applies 084 once, and no step
/// at start fills a list.
#[tokio::test]
async fn a_list_saved_empty_after_084_stays_empty_across_restarts() {
    let Some(db) = TestDb::create(false).await else {
        return;
    };
    let pool = &db.pool;
    let google = bind(
        pool,
        Binding {
            mailbox: Some(SETTINGS),
            ..binding("oauth2", "google")
        },
    )
    .await;
    let none = profile(pool, OWNER_TENANT, "None", json!([]), &[google], false).await;
    for _ in 0..2 {
        apply_migrations(pool).await.expect("a restart migrates");
    }
    assert_eq!(tools_of(pool, none).await, json!([]));
    assert!(
        audit_rows(pool).await.is_empty(),
        "a restart changed a profile's tools"
    );
    db.remove().await;
}
