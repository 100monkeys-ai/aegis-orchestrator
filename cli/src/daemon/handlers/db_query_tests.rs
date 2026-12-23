// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `POST /v1/db/query`: rows only, read-only, and never the connection URL.
//!
//! The tests that reach a database use the CI PostgreSQL
//! (`AEGIS_TEST_POSTGRES_URL`) with a login role of their own that only
//! reads (`pg_read_all_data`), dropped at the end.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};

use aegis_orchestrator_core::application::secret_write_service::SecretStoreKind;
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::vault_audit::{VaultAction, VaultAuditSink};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

use super::{
    connect_options, db_query_router, redact, run_read_only, DbQueryState, QueryRefusal, MAX_ROWS,
};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, serve_with_teams, Memberships, Teams,
};

const OWNER: &str = "6c4a0000-team-owner";
const ADMIN: &str = "6c4a0001-team-admin";
const MEMBER: &str = "6c4a0002-team-member";
const PASSWORD: &str = "s3cr3t-pw%2Fx";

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

/// A login role on the test PostgreSQL that only reads, and its URL (with a
/// password the trust authentication ignores, so redaction is tested on
/// one). Dropped by [`Reader::drop_role`].
struct Reader {
    admin_url: String,
    role: String,
    url: String,
}

impl Reader {
    async fn create() -> Option<Self> {
        let admin_url = postgres_url()?;
        let role = format!("pgq_reader_{}", uuid::Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&admin_url)
            .await
            .expect("connect as admin");
        sqlx::raw_sql(&format!(
            "CREATE ROLE {role} LOGIN; GRANT pg_read_all_data TO {role};"
        ))
        .execute(&mut admin)
        .await
        .expect("create the reader role");
        let _ = admin.close().await;
        let opts = PgConnectOptions::from_str(&admin_url).unwrap();
        let url = format!(
            "postgres://{role}:{PASSWORD}@{}:{}/{}",
            opts.get_host(),
            opts.get_port(),
            opts.get_database().unwrap_or("postgres")
        );
        Some(Self {
            admin_url,
            role,
            url,
        })
    }

    fn secret(&self) -> SensitiveString {
        SensitiveString::new(self.url.clone())
    }

    /// Run `sql` as the test server's superuser; `{role}` names the reader.
    async fn admin(&self, sql: &str) {
        let mut admin = PgConnection::connect(&self.admin_url)
            .await
            .expect("connect as admin");
        sqlx::raw_sql(&sql.replace("{role}", &self.role))
            .execute(&mut admin)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let _ = admin.close().await;
    }

    async fn drop_role(self) {
        let mut admin = PgConnection::connect(&self.admin_url)
            .await
            .expect("connect as admin");
        let _ = sqlx::raw_sql(&format!("DROP ROLE IF EXISTS {}", self.role))
            .execute(&mut admin)
            .await;
        let _ = admin.close().await;
    }
}

/// Every form of `url`'s parts a leak could take.
fn leaks(url: &str) -> Vec<String> {
    let mut parts = vec![
        url.to_string(),
        PASSWORD.to_string(),
        "s3cr3t-pw/x".to_string(),
    ];
    if let Some(user) = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once(':'))
        .map(|(u, _)| u.to_string())
    {
        parts.push(user);
    }
    parts
}

fn assert_no_leak(text: &str, url: &str) {
    for part in leaks(url) {
        assert!(!text.contains(&part), "{part:?} was answered in {text:?}");
    }
}

#[test]
fn redaction_removes_the_url_its_user_password_and_host() {
    let url =
        "postgresql://pgq-reader:p%40ss-w0rd@db.example.psdb.cloud:6432/aegis?sslmode=verify-full";
    let message = format!(
        "error connecting to {url}: password authentication failed for user \"pgq-reader\" (p@ss-w0rd) at db.example.psdb.cloud:6432"
    );
    let redacted = redact(&message, url);
    for part in [
        url,
        "pgq-reader",
        "p%40ss-w0rd",
        "p@ss-w0rd",
        "db.example.psdb.cloud",
    ] {
        assert!(!redacted.contains(part), "{part:?} left in {redacted:?}");
    }
    assert!(redacted.contains("password authentication failed"));
}

/// A connection that fails, for an unreachable port or an unresolvable
/// host, answers a sentence with no part of the URL.
#[tokio::test]
async fn a_connection_failure_is_answered_without_the_url() {
    for url in [
        format!("postgres://pgq-leak-user:{PASSWORD}@127.0.0.1:1/aegis"),
        format!(
            "postgres://pgq-leak-user:{PASSWORD}@pgq-leak-host.invalid:6432/aegis?sslmode=require"
        ),
        format!("not a url pgq-leak-user {PASSWORD}"),
    ] {
        let refusal = run_read_only(&SensitiveString::new(url.clone()), "SELECT 1")
            .await
            .expect_err("nothing answers there");
        assert_eq!(refusal, QueryRefusal::Unreachable, "{url}");
        for text in [refusal.sentence(), format!("{refusal:?}")] {
            assert_no_leak(&text, &url);
            assert!(!text.contains("pgq-leak-host"), "{text}");
        }
    }
}

#[tokio::test]
async fn a_read_only_role_answers_the_rows() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    let answer = run_read_only(
        &reader.secret(),
        "-- one statement, its comment and its semicolon\n\
         SELECT 1 AS a, NULL::text AS b, 'x|y' AS c;\n",
    )
    .await;
    reader.drop_role().await;
    let answer = answer.expect("the rows");
    assert!(!answer.truncated);
    assert_eq!(answer.results.len(), 1, "{answer:?}");
    assert_eq!(answer.results[0].columns, ["a", "b", "c"]);
    assert_eq!(
        answer.results[0].rows,
        vec![vec![Some("1".to_string()), None, Some("x|y".to_string())]]
    );
}

/// No statement can make its own session writable: a file is one
/// statement, run inside a read-only transaction that has already taken
/// its snapshot, so neither `SET TRANSACTION READ WRITE` nor turning the
/// session's default off, before or after a `COMMIT`, reaches a write.
/// The write tried is a temporary table, which every role may create
/// outside a read-only transaction.
#[tokio::test]
async fn a_statement_cannot_make_its_session_writable() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    let mut answers = Vec::new();
    for sql in [
        "CREATE TEMP TABLE pgq_t (x int)",
        "SET TRANSACTION READ WRITE",
        "SELECT set_config('transaction_read_only', 'off', true)",
        "SET TRANSACTION READ WRITE; CREATE TEMP TABLE pgq_t (x int)",
        "SET default_transaction_read_only = off; CREATE TEMP TABLE pgq_t (x int)",
        "COMMIT; SET default_transaction_read_only = off; CREATE TEMP TABLE pgq_t (x int)",
        "ROLLBACK; SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; \
         CREATE TEMP TABLE pgq_t (x int)",
    ] {
        answers.push((sql, run_read_only(&reader.secret(), sql).await));
    }
    let url = reader.url.clone();
    reader.drop_role().await;
    for (sql, answer) in answers {
        match answer {
            Err(QueryRefusal::Query(message)) => assert_no_leak(&message, &url),
            other => panic!("{sql:?} was not refused: {other:?}"),
        }
    }
}

/// A role is not used when it can write any table: by a direct grant (a
/// column's included), by owning it, or through a role it belongs to,
/// inherited or not.
#[tokio::test]
async fn a_role_that_can_write_a_table_is_refused() {
    for (case, setup) in [
        ("insert", "GRANT INSERT ON pgq_w_{role} TO {role}"),
        ("update", "GRANT UPDATE ON pgq_w_{role} TO {role}"),
        ("delete", "GRANT DELETE ON pgq_w_{role} TO {role}"),
        ("truncate", "GRANT TRUNCATE ON pgq_w_{role} TO {role}"),
        ("column", "GRANT UPDATE (x) ON pgq_w_{role} TO {role}"),
        (
            "owner",
            "CREATE ROLE {role}_g NOLOGIN; ALTER TABLE pgq_w_{role} OWNER TO {role}_g; \
             GRANT {role}_g TO {role}",
        ),
        (
            "member",
            "CREATE ROLE {role}_g NOLOGIN; GRANT INSERT ON pgq_w_{role} TO {role}_g; \
             GRANT {role}_g TO {role}",
        ),
        (
            "noinherit",
            "CREATE ROLE {role}_g NOLOGIN; GRANT DELETE ON pgq_w_{role} TO {role}_g; \
             GRANT {role}_g TO {role}; ALTER ROLE {role} NOINHERIT",
        ),
    ] {
        let Some(reader) = Reader::create().await else {
            return;
        };
        reader
            .admin(&format!("CREATE TABLE pgq_w_{{role}} (x int); {setup}"))
            .await;
        let answer = run_read_only(&reader.secret(), "SELECT 1").await;
        reader
            .admin("DROP TABLE pgq_w_{role}; DROP ROLE IF EXISTS {role}_g")
            .await;
        reader.drop_role().await;
        assert_eq!(answer.err(), Some(QueryRefusal::RoleMayWrite), "{case}");
    }
}

/// The write-role check leaves out exactly `pg_catalog` and
/// `information_schema`, by name: a write grant on a table in a user schema
/// whose name merely starts with `pg_` still refuses the role.
#[tokio::test]
async fn a_write_grant_in_a_pg_prefixed_user_schema_is_refused() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    // `pg_` names are reserved; the superuser may take one with this set.
    reader
        .admin(
            "SET allow_system_table_mods = on; CREATE SCHEMA pg_x_{role}; \
             CREATE TABLE pg_x_{role}.t (x int); \
             GRANT USAGE ON SCHEMA pg_x_{role} TO {role}; \
             GRANT INSERT ON pg_x_{role}.t TO {role}",
        )
        .await;
    let answer = run_read_only(&reader.secret(), "SELECT 1").await;
    reader
        .admin("SET allow_system_table_mods = on; DROP SCHEMA pg_x_{role} CASCADE")
        .await;
    reader.drop_role().await;
    assert_eq!(answer.err(), Some(QueryRefusal::RoleMayWrite));
}

/// A write is refused: the session is read-only and the role cannot write.
#[tokio::test]
async fn a_write_is_refused() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    let mut refusals = Vec::new();
    for sql in [
        "CREATE TABLE pgq_should_not_exist (x int)",
        "INSERT INTO pg_catalog.pg_description VALUES (0, 0, 0, 'x')",
    ] {
        refusals.push(run_read_only(&reader.secret(), sql).await);
    }
    let url = reader.url.clone();
    reader.drop_role().await;
    for refusal in refusals {
        match refusal {
            Err(QueryRefusal::Query(message)) => assert_no_leak(&message, &url),
            other => panic!("a write was not refused: {other:?}"),
        }
    }
}

/// A role that can write (here the test server's superuser) is not used.
#[tokio::test]
async fn a_role_that_can_write_is_refused() {
    let Some(admin) = postgres_url() else {
        return;
    };
    let refusal = run_read_only(&SensitiveString::new(admin), "SELECT 1")
        .await
        .expect_err("a superuser is not used");
    assert_eq!(refusal, QueryRefusal::RoleMayWrite);
}

/// The database's own message, which can name the role, is redacted.
#[tokio::test]
async fn a_query_error_naming_the_role_is_redacted() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    let refusal = run_read_only(&reader.secret(), "SELECT current_user::text::int").await;
    let (url, role) = (reader.url.clone(), reader.role.clone());
    reader.drop_role().await;
    match refusal {
        Err(QueryRefusal::Query(message)) => {
            assert!(!message.contains(&role), "{message}");
            assert_no_leak(&message, &url);
            assert!(message.contains("invalid input syntax"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_rows_are_capped() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    let answer = run_read_only(
        &reader.secret(),
        &format!("SELECT n FROM generate_series(1, {}) AS n", MAX_ROWS + 10),
    )
    .await;
    reader.drop_role().await;
    let answer = answer.expect("the rows");
    assert!(answer.truncated);
    assert_eq!(answer.results[0].rows.len(), MAX_ROWS);
}

// ─── The route, through the daemon's authentication stack ───────────────

struct Served {
    base: String,
    team: Team,
    audit: Arc<InMemoryVaultAuditSink>,
}

/// The route served for one team, `OWNER` its owner, `ADMIN` an admin and
/// `MEMBER` a plain member, all active, whose store holds `url` at
/// `planetscale/pgq-reader`, field `url`, when given, written where the
/// workspace store's own writes (`aegis secret write`) put that path.
async fn serve(url: Option<&str>) -> Served {
    let team = Team::provision("Infrastructure".into(), OWNER.into(), TenantTier::Business)
        .expect("a team");
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        Arc::new(EventBus::new(16)),
    ));
    if let Some(url) = url {
        let at = SecretStoreKind::Workspace
            .location(&team.tenant_id, "planetscale/pgq-reader")
            .expect("the workspace store's path");
        secrets
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("url".to_string(), SensitiveString::new(url))]),
                &aegis_orchestrator_core::domain::secrets::AccessContext::system("test"),
            )
            .await
            .expect("store the URL");
    }
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team.clone()]));
    let memberships: Arc<dyn MembershipRepository> = Arc::new(Memberships(vec![
        Membership::new_active(team.id, OWNER.into(), MembershipRole::Owner),
        Membership::new_active(team.id, ADMIN.into(), MembershipRole::Admin),
        Membership::new_active(team.id, MEMBER.into(), MembershipRole::Member),
    ]));
    let router = db_query_router(DbQueryState {
        secrets_manager: secrets,
        audit: audit.clone() as Arc<dyn VaultAuditSink>,
        teams: Some(teams.clone()),
        memberships: Some(memberships.clone()),
    });
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[
            ("owner", consumer(OWNER), ""),
            ("admin", consumer(ADMIN), ""),
            ("member", consumer(MEMBER), ""),
        ])),
        Some(memberships),
        Some(teams),
    )
    .await;
    Served { base, team, audit }
}

async fn post(
    base: &str,
    bearer: Option<&str>,
    workspace: Option<&str>,
    sql: &str,
) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .post(format!("{base}/v1/db/query"))
        .json(&json!({ "sql": sql }));
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    if let Some(workspace) = workspace {
        request = request.header("X-Tenant-Id", workspace);
    }
    let response = request.send().await.expect("loopback request");
    let status = response.status().as_u16();
    (status, response.text().await.unwrap_or_default())
}

#[tokio::test]
async fn the_owner_querying_in_the_team_gets_the_rows_and_an_audit_row() {
    let Some(reader) = Reader::create().await else {
        return;
    };
    let served = serve(Some(&reader.url)).await;
    let (status, body) = post(
        &served.base,
        Some("owner"),
        Some(served.team.tenant_id.as_str()),
        "SELECT 'ok' AS answer",
    )
    .await;
    let url = reader.url.clone();
    reader.drop_role().await;
    assert_eq!(status, 200, "{body}");
    assert_no_leak(&body, &url);
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["results"][0]["rows"], json!([["ok"]]));
    let rows = served.audit.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, VaultAction::WorkspaceSecretUsed);
    assert_eq!(rows[0].actor_id, OWNER);
    assert_eq!(rows[0].after_state["outcome"], "answered");
    assert_eq!(rows[0].after_state["purpose"], "db-query");
}

/// The route's refusals: no identity, no team workspace, no stored URL,
/// and an unreachable database, whose answer carries no part of the URL.
#[tokio::test]
async fn the_route_refuses_without_a_team_a_url_or_a_database() {
    let unreachable = format!("postgres://pgq-leak-user:{PASSWORD}@127.0.0.1:1/aegis");
    let served = serve(Some(&unreachable)).await;
    let team = served.team.tenant_id.as_str().to_string();

    let (status, _) = post(&served.base, None, Some(&team), "SELECT 1").await;
    assert_eq!(status, 401);

    let (status, body) = post(&served.base, Some("owner"), None, "SELECT 1").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("not_a_team_workspace"), "{body}");

    let (status, body) = post(&served.base, Some("owner"), Some(&team), "SELECT 1").await;
    assert_eq!(status, 502, "{body}");
    assert!(body.contains("database_unreachable"), "{body}");
    assert_no_leak(&body, &unreachable);

    let (status, body) = post(&served.base, Some("owner"), Some(&team), "  ").await;
    assert_eq!(status, 400, "{body}");

    let empty = serve(None).await;
    let (status, body) = post(
        &empty.base,
        Some("owner"),
        Some(empty.team.tenant_id.as_str()),
        "SELECT 1",
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("no_database"), "{body}");

    let outcomes: Vec<_> = served
        .audit
        .rows()
        .await
        .iter()
        .map(|r| r.after_state["outcome"].clone())
        .collect();
    assert_eq!(
        outcomes,
        [
            json!("not_a_team_workspace"),
            json!("database_unreachable"),
            json!("bad_sql")
        ]
    );
}

/// On a node with no authentication layer every request comes without an
/// identity; the refusal still writes its audit row.
#[tokio::test]
async fn a_refusal_without_an_identity_writes_an_audit_row() {
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let router = db_query_router(DbQueryState {
        secrets_manager: Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        )),
        audit: audit.clone() as Arc<dyn VaultAuditSink>,
        teams: None,
        memberships: None,
    });
    let base = serve_with_teams(router, None, None, None).await;
    let (status, body) = post(&base, None, None, "SELECT 1").await;
    assert_eq!(status, 401, "{body}");
    let rows = audit.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, VaultAction::WorkspaceSecretUsed);
    assert_eq!(rows[0].actor_id, "anonymous");
    assert_eq!(rows[0].after_state["outcome"], "authentication_required");
}

/// Membership alone is not enough: in the AEGIS Infrastructure team the
/// route reads every table of the platform. A plain member is refused 403
/// with an audit row; an admin, like the owner, is let through (here to an
/// unreachable database).
#[tokio::test]
async fn only_the_teams_owner_or_an_admin_may_query() {
    let unreachable = format!("postgres://pgq-leak-user:{PASSWORD}@127.0.0.1:1/aegis");
    let served = serve(Some(&unreachable)).await;
    let team = served.team.tenant_id.as_str().to_string();

    let (status, body) = post(&served.base, Some("member"), Some(&team), "SELECT 1").await;
    assert_eq!(status, 403, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["error"], "not_a_team_admin");
    assert_eq!(
        body["message"],
        "A database query needs the team's owner or an admin; you are a member."
    );

    for who in ["admin", "owner"] {
        let (status, body) = post(&served.base, Some(who), Some(&team), "SELECT 1").await;
        assert_eq!(status, 502, "{who}: {body}");
        assert!(body.contains("database_unreachable"), "{who}: {body}");
    }

    let rows = served.audit.rows().await;
    let seen: Vec<_> = rows
        .iter()
        .map(|r| (r.actor_id.as_str(), r.after_state["outcome"].clone()))
        .collect();
    assert_eq!(
        seen,
        [
            (MEMBER, json!("not_a_team_admin")),
            (ADMIN, json!("database_unreachable")),
            (OWNER, json!("database_unreachable")),
        ]
    );
}

/// The stored URL keeps libpq's `sslrootcert=system`. It is not read as a
/// certificate file named "system": the client verifies the server against
/// its own trust roots, still `verify-full`, with every other part kept.
#[test]
fn sslrootcert_system_is_the_clients_own_trust_roots() {
    use sqlx::ConnectOptions;
    let options = connect_options(
        "postgresql://pgq_reader:pw@db.example.com:6432/aegis?sslmode=verify-full&sslrootcert=system",
    )
    .expect("the URL parses");
    assert!(matches!(
        options.get_ssl_mode(),
        sqlx::postgres::PgSslMode::VerifyFull
    ));
    assert_eq!(options.get_host(), "db.example.com");
    assert_eq!(options.get_port(), 6432);
    assert_eq!(options.get_database(), Some("aegis"));
    let url = options.to_url_lossy().to_string();
    assert!(!url.contains("sslrootcert"), "{url}");
}

/// The query's future is `Send`, as the route's handler must be; built,
/// never polled.
#[test]
fn the_query_future_is_send() {
    fn send<T: Send>(_: T) {}
    let url = SensitiveString::new(String::new());
    send(run_read_only(&url, "SELECT 1"));
}
