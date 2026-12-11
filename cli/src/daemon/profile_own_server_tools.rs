// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The data step `profile_own_server_tools` (AEGIS ADR-158, Update of
//! 2026-12-11).
//!
//! Until that Update a profile's allow-list was never read for an own
//! server's tools: a profile naming the server let every tool of it through,
//! whatever its list said. Since then the list governs them one by one, as
//! it governs every other family. So that no person loses a tool they use
//! today, this step runs once, at the daemon's start after the schema
//! migrations and after `own_server_scope_suffix`, and appends `<family>.*`
//! to the allow-list of every profile that:
//!
//! - is narrowed (its list is not empty: an empty list already admits every
//!   tool), and
//! - names an own server (a `secret` binding with a `service_url` whose
//!   provider is not one of this node's `seal_gateway.remote_servers`)
//!   whose `<family>.*` the list does not hold.
//!
//! Each profile then admits exactly what it admitted before. Forward-only:
//! nothing is removed and the step is never reversed. It records its name in
//! `data_steps` (migration 056) in the transaction that changes the rows, so
//! a second start, or a second process starting at once, changes nothing.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::{PgPool, Row};
use tracing::{error, info};

/// The step's name in `data_steps`.
pub const STEP: &str = "profile_own_server_tools";

/// The allow-list `stored` with `<family>.*` appended for each of
/// `own_families` it does not hold, or `None` when it is unchanged: an empty
/// list (every tool already), a list that is not an array, or one holding
/// every family already.
pub fn widened(stored: &Value, own_families: &[String]) -> Option<Value> {
    let list = stored.as_array()?;
    if list.is_empty() {
        return None;
    }
    let mut out = list.clone();
    let mut added = false;
    for family in own_families {
        let every = Value::String(format!("{family}.*"));
        if !out.contains(&every) {
            out.push(every);
            added = true;
        }
    }
    added.then_some(Value::Array(out))
}

/// Run the step, once: how many profiles it widened, or `None` when it had
/// already run. Every change and the record that it ran are one
/// transaction.
pub async fn run(pool: &PgPool, remote_servers: &[String]) -> Result<Option<u64>> {
    let mut tx = pool.begin().await.context("begin the step's transaction")?;
    let claimed =
        sqlx::query("INSERT INTO data_steps (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
            .bind(STEP)
            .execute(&mut *tx)
            .await
            .context("record the step in data_steps")?
            .rows_affected();
    if claimed == 0 {
        tx.rollback().await.context("end the step's transaction")?;
        return Ok(None);
    }

    let remote: HashSet<&str> = remote_servers.iter().map(String::as_str).collect();
    let own = sqlx::query(
        "SELECT id, provider FROM credential_bindings \
         WHERE credential_type = 'secret' AND service_url IS NOT NULL",
    )
    .fetch_all(&mut *tx)
    .await
    .context("read the own servers")?;
    let mut family_of: HashMap<uuid::Uuid, String> = HashMap::new();
    for row in own {
        let id: uuid::Uuid = row.try_get("id").context("credential_bindings.id")?;
        let provider: String = row.try_get("provider").context("provider")?;
        if !remote.contains(provider.as_str()) {
            family_of.insert(id, provider);
        }
    }

    let bound = sqlx::query(
        "SELECT pb.profile_id, pb.binding_id FROM profile_bindings pb \
         JOIN profiles p ON p.id = pb.profile_id \
         WHERE p.deleted_at IS NULL ORDER BY pb.profile_id, pb.position",
    )
    .fetch_all(&mut *tx)
    .await
    .context("read the profiles' bindings")?;
    let mut families_of: HashMap<uuid::Uuid, Vec<String>> = HashMap::new();
    for row in bound {
        let profile: uuid::Uuid = row.try_get("profile_id").context("profile_id")?;
        let binding: uuid::Uuid = row.try_get("binding_id").context("binding_id")?;
        if let Some(family) = family_of.get(&binding) {
            let families = families_of.entry(profile).or_default();
            if !families.contains(family) {
                families.push(family.clone());
            }
        }
    }

    let mut widened_count = 0;
    for (profile, families) in &families_of {
        let row = sqlx::query("SELECT tools FROM profiles WHERE id = $1 FOR UPDATE")
            .bind(profile)
            .fetch_one(&mut *tx)
            .await
            .with_context(|| format!("read profile {profile}"))?;
        let stored: Value = row.try_get("tools").context("profiles.tools")?;
        if let Some(tools) = widened(&stored, families) {
            sqlx::query("UPDATE profiles SET tools = $2 WHERE id = $1")
                .bind(profile)
                .bind(&tools)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("widen profile {profile}"))?;
            widened_count += 1;
        }
    }
    tx.commit().await.context("commit the step")?;
    Ok(Some(widened_count))
}

/// Run the step at the daemon's start and log how many profiles it kept
/// whole. A step that fails is logged and the daemon starts: nothing was
/// changed, and the next start runs it again.
pub async fn run_at_start(pool: &PgPool, remote_servers: &[String]) {
    match run(pool, remote_servers).await {
        Ok(Some(widened)) => info!(
            step = STEP,
            widened,
            "The data step {STEP} appended <family>.* for their own servers to {widened} narrowed profiles, so each admits what it admitted before"
        ),
        Ok(None) => info!(step = STEP, "The data step {STEP} has run before"),
        Err(e) => error!(
            step = STEP,
            error = %format!("{e:#}"),
            "The data step {STEP} failed and changed nothing; it runs again at the next start"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn families(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_narrowed_list_gains_each_own_servers_family_once() {
        assert_eq!(
            widened(&json!(["mail.list"]), &families(&["acme-1a2b3c4d"])),
            Some(json!(["mail.list", "acme-1a2b3c4d.*"]))
        );
        assert_eq!(
            widened(
                &json!(["mail.list", "acme-1a2b3c4d.read"]),
                &families(&["acme-1a2b3c4d", "beta-1a2b3c4d"])
            ),
            Some(json!([
                "mail.list",
                "acme-1a2b3c4d.read",
                "acme-1a2b3c4d.*",
                "beta-1a2b3c4d.*"
            ])),
            "an exact name was never enforced, so the family keeps the server whole"
        );
    }

    #[test]
    fn an_empty_list_or_one_holding_the_family_is_left_as_it_is() {
        assert_eq!(widened(&json!([]), &families(&["acme-1a2b3c4d"])), None);
        assert_eq!(
            widened(&json!(["acme-1a2b3c4d.*"]), &families(&["acme-1a2b3c4d"])),
            None
        );
        assert_eq!(widened(&json!(["mail.list"]), &[]), None);
        assert_eq!(widened(&json!("not a list"), &families(&["acme"])), None);
    }
}
