// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `POST /v1/db/query`: a team workspace runs a read-only SQL file against
//! the database its store names, and is answered with the rows alone.
//!
//! The connection URL is the workspace secret `planetscale/pgq-reader`,
//! field `url` (the workspace store's path, as `aegis secret write` names
//! it; ((secret.planetscale/pgq-reader#url)) in a workflow), read inside
//! the orchestrator and
//! never answered: not in the rows, not in an error, not in a log line. The
//! role it names must be one that cannot write, itself or through any role
//! it belongs to (no superuser, no `pg_write_all_data`, no `postgres`, no
//! relation of its own, no write grant). A query is one statement, run in a
//! read-only transaction that has already taken its snapshot, on a session
//! whose default is read-only, with a statement timeout; the answer is
//! capped. Every query, answered or refused, writes a vault
//! audit row (`vault.workspace_secret_used`).

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{Column, Connection, Either, Executor, Row};

use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SecretsError, SensitiveString};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::team::{
    MembershipRepository, MembershipRole, MembershipStatus, TeamRepository,
};
use aegis_orchestrator_core::domain::vault_audit::{
    append_after_act, BindingAuditState, VaultAction, VaultAuditRow, VaultAuditSink, VaultCaller,
    OUTCOME_ANSWERED,
};
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;
use aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager;

/// The workspace secret holding the read-only connection URL.
pub(crate) const DB_QUERY_SECRET: &str = "planetscale/pgq-reader#url";

/// How long one statement may run.
pub(crate) const STATEMENT_TIMEOUT: &str = "30s";

/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The most rows one query answers; more are cut and the answer says so.
pub(crate) const MAX_ROWS: usize = 5_000;

/// The largest SQL file a query takes.
pub(crate) const MAX_SQL_BYTES: usize = 64 * 1024;

/// What a refused query answers. No sentence carries the connection URL or
/// any part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueryRefusal {
    /// The request acts in no team workspace.
    NotATeam,
    /// The caller is not the team's owner or an admin; why, as a clause.
    NotATeamAdmin(String),
    /// The caller's role in the team could not be read.
    MembershipUnavailable,
    /// The SQL is empty or larger than [`MAX_SQL_BYTES`].
    BadSql,
    /// The team's store holds no `planetscale/pgq-reader`, field `url`.
    NoDatabase,
    /// The store could not be read.
    StoreUnavailable,
    /// The stored URL could not be used to reach the database.
    Unreachable,
    /// The stored role can write, so it is not used.
    RoleMayWrite,
    /// The database refused the query; its message, redacted.
    Query(String),
}

impl QueryRefusal {
    /// The code the answer and the audit row name.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            QueryRefusal::NotATeam => "not_a_team_workspace",
            QueryRefusal::NotATeamAdmin(_) => "not_a_team_admin",
            QueryRefusal::MembershipUnavailable => "membership_unavailable",
            QueryRefusal::BadSql => "bad_sql",
            QueryRefusal::NoDatabase => "no_database",
            QueryRefusal::StoreUnavailable => "store_unavailable",
            QueryRefusal::Unreachable => "database_unreachable",
            QueryRefusal::RoleMayWrite => "role_may_write",
            QueryRefusal::Query(_) => "query_refused",
        }
    }

    /// The sentence the answer is told with.
    pub(crate) fn sentence(&self) -> String {
        match self {
            QueryRefusal::NotATeamAdmin(clause) => {
                format!("A database query needs the team's owner or an admin; {clause}.")
            }
            QueryRefusal::MembershipUnavailable => {
                "Your role in the team could not be read.".to_string()
            }
            QueryRefusal::NotATeam => {
                "A database query runs in a team workspace: act in the team whose store holds planetscale/pgq-reader.".to_string()
            }
            QueryRefusal::BadSql => format!(
                "Send one SQL file of 1 to {MAX_SQL_BYTES} bytes as \"sql\"."
            ),
            QueryRefusal::NoDatabase => {
                "This workspace's store holds no planetscale/pgq-reader with a field url.".to_string()
            }
            QueryRefusal::StoreUnavailable => {
                "The workspace's store could not be read.".to_string()
            }
            QueryRefusal::Unreachable => {
                "The database could not be reached with the stored connection.".to_string()
            }
            QueryRefusal::RoleMayWrite => {
                "The stored role can write, so it is not used: store a role that only reads (pg_read_all_data).".to_string()
            }
            QueryRefusal::Query(message) => format!("The database refused the query: {message}"),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            QueryRefusal::NotATeam
            | QueryRefusal::NotATeamAdmin(_)
            | QueryRefusal::RoleMayWrite => StatusCode::FORBIDDEN,
            QueryRefusal::MembershipUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            QueryRefusal::BadSql | QueryRefusal::Query(_) => StatusCode::BAD_REQUEST,
            QueryRefusal::NoDatabase => StatusCode::NOT_FOUND,
            QueryRefusal::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            QueryRefusal::Unreachable => StatusCode::BAD_GATEWAY,
        }
    }
}

impl IntoResponse for QueryRefusal {
    fn into_response(self) -> Response {
        (
            self.status(),
            Json(json!({ "error": self.code(), "message": self.sentence() })),
        )
            .into_response()
    }
}

/// The rows of one statement that answered any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ResultSet {
    pub(crate) columns: Vec<String>,
    /// Each value as the database's text form; `None` is NULL.
    pub(crate) rows: Vec<Vec<Option<String>>>,
}

/// A query's answer: each statement's rows, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct QueryAnswer {
    pub(crate) results: Vec<ResultSet>,
    /// True when rows past [`MAX_ROWS`] were cut.
    pub(crate) truncated: bool,
}

/// The parts of a connection URL that must never be answered: the whole
/// URL, its user, its password (as written and percent-decoded) and its
/// host. Empty parts are left out.
fn secret_parts(url: &str) -> Vec<String> {
    let mut parts = vec![url.to_string()];
    if let Some((_, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?']).next().unwrap_or("");
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        if let Some(userinfo) = userinfo {
            let (user, password) = match userinfo.split_once(':') {
                Some((u, p)) => (u, Some(p)),
                None => (userinfo, None),
            };
            for raw in [Some(user), password].into_iter().flatten() {
                parts.push(raw.to_string());
                parts.push(
                    percent_encoding::percent_decode_str(raw)
                        .decode_utf8_lossy()
                        .into_owned(),
                );
            }
        }
        let host = hostport
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(hostport);
        parts.push(hostport.to_string());
        parts.push(host.to_string());
    }
    parts.retain(|p| !p.is_empty());
    // The longest first, so a part inside another is not left half-shown.
    parts.sort_by_key(|p| std::cmp::Reverse(p.len()));
    parts.dedup();
    parts
}

/// `message` with every part of `url` that must never be answered replaced
/// by `[redacted]`.
pub(crate) fn redact(message: &str, url: &str) -> String {
    let mut out = message.to_string();
    for part in secret_parts(url) {
        out = out.replace(&part, "[redacted]");
    }
    out
}

/// Whether the connected role can write. It can when it, or any role it
/// belongs to (inherited or not, since a member may `SET ROLE`), is a
/// superuser, is `pg_write_all_data` or `postgres`, owns a table, view,
/// sequence or materialized view, holds INSERT, UPDATE, DELETE or TRUNCATE
/// on a table or view (a column's INSERT or UPDATE included), or holds
/// USAGE or UPDATE on a sequence. The system schemas are left out: only a
/// superuser owns or grants there, and `pg_settings` grants UPDATE to PUBLIC
/// (it is how SET is spelled as an UPDATE), which writes no data.
const ROLE_MAY_WRITE: &str = "SELECT EXISTS (\
     SELECT 1 FROM pg_roles m \
     WHERE pg_has_role(current_user, m.oid, 'MEMBER') \
       AND (m.rolsuper \
            OR m.rolname IN ('pg_write_all_data', 'postgres') \
            OR EXISTS (SELECT 1 FROM pg_class c \
                       WHERE c.relkind IN ('r', 'p', 'v', 'f', 'm', 'S') \
                         AND c.relnamespace NOT IN ('pg_catalog'::regnamespace, \
                                                    'information_schema'::regnamespace) \
                         AND (c.relowner = m.oid \
                              OR (c.relkind = 'S' \
                                  AND has_sequence_privilege(m.oid, c.oid, 'USAGE, UPDATE')) \
                              OR (c.relkind <> 'S' \
                                  AND (has_table_privilege(m.oid, c.oid, \
                                           'INSERT, UPDATE, DELETE, TRUNCATE') \
                                       OR has_any_column_privilege(m.oid, c.oid, \
                                           'INSERT, UPDATE')))))))";

/// Opens the transaction a query runs in: read-only, with its snapshot
/// already taken, so no statement in it can set it read-write.
const BEGIN_READ_ONLY: &str = "BEGIN TRANSACTION READ ONLY; SELECT 1";

/// The connection options `url` names. libpq's `sslrootcert=system` (trust
/// the system's roots) is not a file, so it is taken as the TLS client's
/// own trust roots rather than read as a path; the stored value is not
/// changed.
pub(crate) fn connect_options(url: &str) -> Result<PgConnectOptions, QueryRefusal> {
    let url = match url.split_once('?') {
        Some((base, query)) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|pair| {
                    !matches!(
                        pair.split_once('='),
                        Some(("sslrootcert" | "ssl-root-cert" | "ssl-ca", "system"))
                    )
                })
                .collect();
            if kept.is_empty() {
                base.to_string()
            } else {
                format!("{base}?{}", kept.join("&"))
            }
        }
        None => url.to_string(),
    };
    PgConnectOptions::from_str(&url).map_err(|_| QueryRefusal::Unreachable)
}

/// Run `sql` read-only on the database `url` names. Only rows are answered;
/// every refusal's sentence is redacted of the URL.
pub(crate) async fn run_read_only(
    url: &SensitiveString,
    sql: &str,
) -> Result<QueryAnswer, QueryRefusal> {
    let url = url.expose().trim();
    let options = connect_options(url)?
        .application_name("aegis-db-query")
        .options([
            ("default_transaction_read_only", "on"),
            ("statement_timeout", STATEMENT_TIMEOUT),
        ]);
    let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, PgConnection::connect_with(&options))
        .await
        .map_err(|_| QueryRefusal::Unreachable)?
        .map_err(|_| QueryRefusal::Unreachable)?;

    let may_write: bool = sqlx::query_scalar(ROLE_MAY_WRITE)
        .fetch_one(&mut conn)
        .await
        .map_err(|e| refusal_of(&e, url))?;
    if may_write {
        let _ = conn.close().await;
        return Err(QueryRefusal::RoleMayWrite);
    }

    // One statement: parsed as a prepared statement, which refuses several.
    // A second statement could end the read-only transaction and turn the
    // session's default off before writing.
    if let Err(e) = prepare_one(&mut conn, sql).await {
        let _ = conn.close().await;
        return Err(refusal_of(&e, url));
    }
    // `fetch_many`, a boxed stream, like the query below: `RawSql::execute`
    // is an `async fn` whose `Executor` bound leaves the handler not `Send`.
    {
        let mut begin = sqlx::raw_sql(BEGIN_READ_ONLY).fetch_many(&mut conn);
        while let Some(item) = begin.next().await {
            item.map_err(|e| refusal_of(&e, url))?;
        }
    }

    let mut answer = QueryAnswer {
        results: Vec::new(),
        truncated: false,
    };
    let mut current = ResultSet {
        columns: Vec::new(),
        rows: Vec::new(),
    };
    let mut count = 0usize;
    {
        let mut stream = sqlx::raw_sql(sql).fetch_many(&mut conn);
        while let Some(item) = stream.next().await {
            match item.map_err(|e| refusal_of(&e, url))? {
                Either::Left(_) => {
                    if !current.rows.is_empty() {
                        answer.results.push(std::mem::replace(
                            &mut current,
                            ResultSet {
                                columns: Vec::new(),
                                rows: Vec::new(),
                            },
                        ));
                    }
                }
                Either::Right(row) => {
                    if count == MAX_ROWS {
                        answer.truncated = true;
                        break;
                    }
                    if current.rows.is_empty() {
                        current.columns =
                            row.columns().iter().map(|c| c.name().to_string()).collect();
                    }
                    let mut values = Vec::with_capacity(row.len());
                    for i in 0..row.len() {
                        let value: Option<String> =
                            row.try_get_unchecked(i).map_err(|e| refusal_of(&e, url))?;
                        values.push(value);
                    }
                    current.rows.push(values);
                    count += 1;
                }
            }
        }
    }
    if !current.rows.is_empty() {
        answer.results.push(current);
    }
    let _ = conn.close().await;
    Ok(answer)
}

/// Prepare `sql` without running it: the server refuses a string of several
/// statements. Boxed as a `Send` future so the handler stays `Send` across
/// sqlx's higher-ranked `Executor` bounds.
fn prepare_one<'c>(
    conn: &'c mut PgConnection,
    sql: &'c str,
) -> futures::future::BoxFuture<'c, Result<(), sqlx::Error>> {
    Box::pin(async move { conn.prepare(sql).await.map(|_| ()) })
}

/// The refusal an error during a query answers: the database's own message,
/// redacted, or that it could not be reached.
fn refusal_of(error: &sqlx::Error, url: &str) -> QueryRefusal {
    match error {
        sqlx::Error::Database(db) => QueryRefusal::Query(redact(db.message(), url)),
        _ => QueryRefusal::Unreachable,
    }
}

/// The state of `POST /v1/db/query`.
#[derive(Clone)]
pub(crate) struct DbQueryState {
    pub(crate) secrets_manager: Arc<SecretsManager>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
    /// The teams, to find the one the request acts in.
    pub(crate) teams: Option<Arc<dyn TeamRepository>>,
    /// The memberships, for the caller's role in that team.
    pub(crate) memberships: Option<Arc<dyn MembershipRepository>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DbQueryBody {
    sql: String,
}

/// `POST /v1/db/query`, over its own narrow state; merged by
/// `router::create_router` beneath the authentication layers.
pub(crate) fn db_query_router(state: DbQueryState) -> Router {
    Router::new()
        .route("/v1/db/query", post(db_query_handler))
        .with_state(state)
}

/// The rows of a read-only query in the team workspace the request acts
/// in, or the refusal's sentence.
pub(crate) async fn db_query_handler(
    State(state): State<DbQueryState>,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Json(body): Json<DbQueryBody>,
) -> Response {
    let workspace = workspace.map(|w| w.0);
    let reference = SecretRef::parse(DB_QUERY_SECRET).expect("the query secret's reference parses");
    let identity = match super::require_identity(identity.as_ref().map(|e| &e.0)) {
        Ok(identity) => identity.clone(),
        Err(refusal) => {
            audit(
                &state,
                ANONYMOUS,
                workspace.as_ref(),
                "authentication_required",
            )
            .await;
            return refusal.into_response();
        }
    };
    let Some(team) = workspace.as_ref().filter(|t| t.is_team()).cloned() else {
        let refusal = QueryRefusal::NotATeam;
        audit(&state, &identity.sub, workspace.as_ref(), refusal.code()).await;
        return refusal.into_response();
    };
    let at = reference.location(&team);
    let answer = query(
        &state,
        &team,
        &identity.sub,
        &at.effective_mount(),
        at.path(),
        &reference.field,
        &body.sql,
    )
    .await;
    let outcome = match &answer {
        Ok(_) => OUTCOME_ANSWERED,
        Err(refusal) => refusal.code(),
    };
    audit(&state, &identity.sub, Some(&team), outcome).await;
    match answer {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

/// The actor of a request that came with no identity.
const ANONYMOUS: &str = "anonymous";

/// Write the audit row of one request: who, the workspace it acted in (the
/// secret's path there; the bare path when it acted in none) and its
/// outcome.
async fn audit(state: &DbQueryState, actor: &str, workspace: Option<&TenantId>, outcome: &str) {
    let reference = SecretRef::parse(DB_QUERY_SECRET).expect("the query secret's reference parses");
    let (mount, path) = match workspace {
        Some(workspace) => {
            let at = reference.location(workspace);
            (at.effective_mount(), at.path().to_string())
        }
        None => (String::new(), reference.path.clone()),
    };
    append_after_act(
        state.audit.as_ref(),
        VaultAuditRow::secret_path(
            actor,
            VaultAction::WorkspaceSecretUsed,
            &mount,
            &path,
            &BindingAuditState {
                caller: VaultCaller::Session,
                tenant_id: workspace.map(|w| w.as_str().to_string()),
                provider: None,
                binding_type: None,
                purpose: Some("db-query".to_string()),
                outcome: outcome.to_string(),
                execution_id: None,
            },
        ),
    )
    .await;
}

/// Refuse a caller who is not the team's owner or an admin: in the AEGIS
/// Infrastructure team this route reads every table of the platform, so
/// membership alone is too weak a gate. Fails closed when the team or the
/// membership cannot be read.
async fn require_owner_or_admin(
    state: &DbQueryState,
    team: &TenantId,
    sub: &str,
) -> Result<(), QueryRefusal> {
    let (Some(teams), Some(memberships)) = (state.teams.as_ref(), state.memberships.as_ref())
    else {
        return Err(QueryRefusal::MembershipUnavailable);
    };
    let not_a_member = || QueryRefusal::NotATeamAdmin("you are not an active member".to_string());
    let team = match teams.find_by_tenant_id(team).await {
        Ok(Some(team)) => team,
        Ok(None) => return Err(not_a_member()),
        Err(_) => return Err(QueryRefusal::MembershipUnavailable),
    };
    let role = memberships
        .find_by_team(&team.id)
        .await
        .map_err(|_| QueryRefusal::MembershipUnavailable)?
        .into_iter()
        .find(|m| m.user_id == sub && m.status == MembershipStatus::Active)
        .map(|m| m.role);
    match role {
        Some(MembershipRole::Owner | MembershipRole::Admin) => Ok(()),
        Some(MembershipRole::Member) => {
            Err(QueryRefusal::NotATeamAdmin("you are a member".to_string()))
        }
        None => Err(not_a_member()),
    }
}

async fn query(
    state: &DbQueryState,
    team: &TenantId,
    sub: &str,
    mount: &str,
    path: &str,
    field: &str,
    sql: &str,
) -> Result<QueryAnswer, QueryRefusal> {
    require_owner_or_admin(state, team, sub).await?;
    if sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES {
        return Err(QueryRefusal::BadSql);
    }
    let url = match state
        .secrets_manager
        .read_secret_field(
            mount,
            path,
            field,
            &AccessContext::system(format!("aegis-db-query:{team}")),
        )
        .await
    {
        Ok(url) => url,
        Err(SecretsError::SecretNotFound { .. }) => return Err(QueryRefusal::NoDatabase),
        Err(_) => return Err(QueryRefusal::StoreUnavailable),
    };
    run_read_only(&url, sql).await
}

#[cfg(test)]
#[path = "db_query_tests.rs"]
mod db_query_tests;
