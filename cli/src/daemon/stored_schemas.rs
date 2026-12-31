// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stored workflows and agents whose schema is over a limit.
//!
//! A schema is held to its limits when it is saved and again when it is used
//! (`domain::tenant_schema`), so one that was stored before a limit came is
//! refused at its next start. This look tells it beforehand: once the daemon
//! serves, it goes through the stored manifests, a few at a time and apart
//! from the serving threads, and logs each such schema's workspace, manifest
//! and place, then one line with their count, also when it is zero. Nothing of
//! a schema's text is logged, and nothing stored is changed.
//!
//! It asks the question a start asks, so it also names a schema that is refused
//! for another reason than its size.
//!
//! **Of several members that start together one looks:** a look takes its row
//! in `data_steps` (migration 056), which nobody takes again for
//! [`ONE_FOR_ALL`]. A look that breaks off gives the row back.
//!
//! An inline spec's version (`workflows.ephemeral`) is left out: it is checked
//! each time it is sent.

use aegis_orchestrator_core::domain::agent::AgentManifest;
use aegis_orchestrator_core::domain::tenant_schema::{check_tenant_value, Unmet};
use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::{PgPool, Row};
use tracing::{error, info, warn};
use uuid::Uuid;

/// The name under which a look is recorded in `data_steps`.
pub const STEP: &str = "stored_schemas_looked_through";

/// For how long one look serves every member, as PostgreSQL writes it.
const ONE_FOR_ALL: &str = "30 minutes";

/// How many manifests are read at once.
const A_FEW: i64 = 20;

/// The stored workflows after an id, each with its input schema.
const WORKFLOWS: &str = "SELECT id, tenant_id, name, version, status, \
     domain_json #> '{metadata,input_schema}' AS held \
     FROM workflows WHERE NOT ephemeral AND id > $1 ORDER BY id LIMIT $2";

/// The stored agents after an id, each with its manifest.
const AGENTS: &str = "SELECT id, tenant_id, name, version, status, manifest_json AS held \
     FROM agents WHERE id > $1 ORDER BY id LIMIT $2";

/// A stored schema that is over a limit. It holds nothing of the schema.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OverLimit {
    /// `workflow` or `agent`.
    pub kind: &'static str,
    pub tenant_id: String,
    pub name: String,
    pub version: String,
    pub status: String,
    /// The field of the manifest it stands in.
    pub place: &'static str,
}

/// What a look found.
#[derive(Debug, Default)]
pub struct Looked {
    /// The workflows and agents looked at.
    pub manifests: usize,
    /// Those of them whose stored manifest does not read.
    pub unread: usize,
    pub over: Vec<OverLimit>,
}

/// Look through the stored workflows and agents: `None` when another start
/// does or just did.
pub async fn look_through(pool: &PgPool) -> Result<Option<Looked>> {
    let taken = sqlx::query(
        "INSERT INTO data_steps (name) VALUES ($1) \
         ON CONFLICT (name) DO UPDATE SET ran_at = now() \
         WHERE data_steps.ran_at < now() - $2::text::interval",
    )
    .bind(STEP)
    .bind(ONE_FOR_ALL)
    .execute(pool)
    .await
    .context("take the look's row in data_steps")?
    .rows_affected();
    if taken == 0 {
        return Ok(None);
    }
    match look_at_all(pool).await {
        Ok(looked) => {
            info!(
                looked_at = looked.manifests,
                over_a_limit = looked.over.len(),
                unread = looked.unread,
                "Looked through the stored schemas: {} over a limit, in {} workflows and agents \
                 ({} of them do not read)",
                looked.over.len(),
                looked.manifests,
                looked.unread
            );
            Ok(Some(looked))
        }
        Err(error) => {
            sqlx::query("DELETE FROM data_steps WHERE name = $1")
                .bind(STEP)
                .execute(pool)
                .await
                .context("give back the look's row in data_steps")?;
            Err(error)
        }
    }
}

/// [`look_through`] beside a daemon that serves. A look that fails is logged,
/// and the next start looks again.
pub async fn look_after_start(pool: &PgPool) {
    match look_through(pool).await {
        Ok(Some(_)) => {}
        Ok(None) => info!("Another start looks through the stored schemas, or just did"),
        Err(error) => error!(
            error = %format!("{error:#}"),
            "The look through the stored schemas broke off; the next start looks again"
        ),
    }
}

async fn look_at_all(pool: &PgPool) -> Result<Looked> {
    let mut looked = Looked::default();
    look_at(pool, "workflow", WORKFLOWS, &mut looked).await?;
    look_at(pool, "agent", AGENTS, &mut looked).await?;
    Ok(looked)
}

/// Go through what `sql` reads, the manifests of one `kind`.
async fn look_at(
    pool: &PgPool,
    kind: &'static str,
    sql: &'static str,
    looked: &mut Looked,
) -> Result<()> {
    let mut after = Uuid::nil();
    loop {
        let rows = sqlx::query(sql)
            .bind(after)
            .bind(A_FEW)
            .fetch_all(pool)
            .await
            .with_context(|| format!("read the stored {kind}s"))?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        after = last.try_get("id")?;
        looked.manifests += rows.len();
        let mut few = Vec::with_capacity(rows.len());
        for row in &rows {
            let named = OverLimit {
                kind,
                tenant_id: row.try_get("tenant_id")?,
                name: row.try_get("name")?,
                version: row.try_get("version")?,
                status: row.try_get("status")?,
                place: "metadata.input_schema",
            };
            few.push((named, row.try_get::<Option<Value>, _>("held")?));
        }
        // A check may take a while and never gives its thread back.
        let found = tokio::task::spawn_blocking(move || {
            few.into_iter()
                .map(|(named, held)| over_a_limit(named, held))
                .collect::<Vec<_>>()
        })
        .await
        .context("check the stored schemas")?;
        for over in found {
            let Some(over) = over else {
                looked.unread += 1;
                continue;
            };
            for one in &over {
                warn!(
                    workspace = %one.tenant_id,
                    kind = one.kind,
                    name = %one.name,
                    version = %one.version,
                    status = %one.status,
                    place = one.place,
                    "A stored schema is over a limit and is refused where it is used"
                );
            }
            looked.over.extend(over);
        }
    }
}

/// The schemas over a limit in what is `held` of the manifest `named`; `None`
/// when it does not read.
fn over_a_limit(named: OverLimit, held: Option<Value>) -> Option<Vec<OverLimit>> {
    let Some(held) = held.filter(|held| !held.is_null()) else {
        return Some(Vec::new());
    };
    if named.kind == "workflow" {
        return Some(if is_refused(&held) {
            vec![named]
        } else {
            Vec::new()
        });
    }
    let manifest: AgentManifest = serde_json::from_value(held).ok()?;
    let over = manifest
        .schemas()
        .filter(|(_, schema)| is_refused(schema))
        .map(|(place, _)| OverLimit {
            place,
            ..named.clone()
        })
        .collect();
    Some(over)
}

/// Whether a start would refuse `schema` itself, whatever its input.
fn is_refused(schema: &Value) -> bool {
    matches!(
        check_tenant_value(schema, &Value::Null),
        Err(Unmet::Schema(_))
    )
}
