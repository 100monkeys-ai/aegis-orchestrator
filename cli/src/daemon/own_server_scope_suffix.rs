// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The data step `own_server_scope_suffix` (AEGIS ADR-137, Update of
//! 2026-12-05, N6).
//!
//! Since N1 an own server's tools are called by its name and its scope's
//! short id (`stripe-3f2a91c0.create_charge`), and its binding's provider
//! holds that family. Once, at the daemon's start after the schema
//! migrations, this step rewrites every stored name of an own server's tools
//! to the suffixed form:
//!
//! - `credential_bindings.provider` of every own server (a `secret` binding
//!   with a `service_url` whose provider is not one of this node's
//!   `seal_gateway.remote_servers`);
//! - the keys of `schedules.contexts`, by the binding ids each key chooses;
//! - the patterns of `profiles.tools`, by the profile's own bindings;
//! - the unrevoked `tool_approval_policies.tool_name`, by the policy's
//!   binding, else by its person's one own server of that name;
//! - the open (`pending`) `tool_approval_requests`, by the request's
//!   binding, `tool_name` and an unsealed `contexts` alike.
//!
//! A conversation's chosen contexts live in Zaru's own database and are
//! read there by binding id. There is no compatibility path for the old
//! names: a name the step cannot map is left as it was, logged with its
//! reason, and counted. One line per table names how many it rewrote and how
//! many it left.
//!
//! Each server keeps its own family: several servers of one scope, distinct
//! by name, stay distinct, and one name in two scopes becomes two families.
//!
//! The step records its name in `data_steps` (migration 056) in the
//! transaction that changes the rows, so a second start, or a second process
//! starting at once, changes nothing.

use std::collections::{BTreeMap, HashMap, HashSet};

use aegis_orchestrator_core::domain::credential::CredentialScope;
use aegis_orchestrator_core::domain::own_mcp::{own_family, scope_owner_id, short_id};
use aegis_orchestrator_core::domain::tenant::TenantId;
use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::{PgPool, Row};
use tracing::{error, info, warn};

/// The step's name in `data_steps`.
pub const STEP: &str = "own_server_scope_suffix";

/// What the step did to one table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub rewritten: u64,
    pub left: u64,
}

/// What the step did, table by table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub credential_bindings: Counts,
    pub schedules: Counts,
    pub profiles: Counts,
    pub tool_approval_policies: Counts,
    pub tool_approval_requests: Counts,
}

impl Outcome {
    fn tables(&self) -> [(&'static str, Counts); 5] {
        [
            ("credential_bindings", self.credential_bindings),
            ("schedules", self.schedules),
            ("profiles", self.profiles),
            ("tool_approval_policies", self.tool_approval_policies),
            ("tool_approval_requests", self.tool_approval_requests),
        ]
    }
}

/// One own server renamed: its former family and its new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renamed {
    pub old: String,
    pub new: String,
    pub owner_user_id: String,
}

/// Every renamed own server, by binding id.
pub type Families = HashMap<String, Renamed>;

/// `<old>.<rest>` as `<new>.<rest>`, and `<old>` alone as `<new>`; `None`
/// when `name` is not one of `old`'s.
pub fn tool_name(name: &str, old: &str, new: &str) -> Option<String> {
    if name == old {
        return Some(new.to_string());
    }
    name.strip_prefix(old)
        .and_then(|rest| rest.strip_prefix('.'))
        .map(|rest| format!("{new}.{rest}"))
}

/// The server a tool name or pattern names: before its first dot.
fn family_of(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

/// The binding ids one contexts choice names: one string, or a list.
fn chosen_ids(choice: &Value) -> Vec<String> {
    match choice {
        Value::String(id) => vec![id.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// A contexts map (`{"<server>": <choice>}`) with each binding id moved
/// under its server's new family, so one name chosen in two scopes becomes
/// two keys. The rewritten map, if anything moved, and how many keys named
/// an own server's former family with no binding the step renamed (left as
/// they were).
pub fn contexts(contexts: &Value, families: &Families) -> (Option<Value>, u64) {
    let Some(map) = contexts.as_object() else {
        return (None, 0);
    };
    let olds: HashSet<&str> = families.values().map(|r| r.old.as_str()).collect();
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut kept: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut moved = false;
    let mut left = 0;
    for (server, choice) in map {
        let ids = chosen_ids(choice);
        let mut staying = Vec::new();
        for id in &ids {
            match families.get(id).filter(|r| &r.old == server) {
                Some(renamed) => {
                    moved = true;
                    let list = out.entry(renamed.new.clone()).or_default();
                    if !list.iter().any(|v| v.as_str() == Some(id.as_str())) {
                        list.push(Value::String(id.clone()));
                    }
                }
                None => staying.push(id.clone()),
            }
        }
        if staying.len() == ids.len() {
            if olds.contains(server.as_str()) && !ids.is_empty() {
                left += 1;
            }
            kept.insert(server.clone(), choice.clone());
        } else if !staying.is_empty() {
            kept.insert(
                server.clone(),
                Value::Array(staying.into_iter().map(Value::String).collect()),
            );
        }
    }
    if !moved {
        return (None, left);
    }
    for (family, ids) in out {
        match kept.get_mut(&family) {
            Some(Value::Array(existing)) => {
                for id in ids {
                    if !existing.contains(&id) {
                        existing.push(id);
                    }
                }
            }
            Some(existing @ Value::String(_)) => {
                let mut list = vec![existing.clone()];
                for id in ids {
                    if !list.contains(&id) {
                        list.push(id);
                    }
                }
                *existing = Value::Array(list);
            }
            _ => {
                kept.insert(family, Value::Array(ids));
            }
        }
    }
    (Some(Value::Object(kept)), left)
}

/// A profile's patterns with each one naming a former family of the
/// profile's own renamed bindings written once for each new family, in
/// order, nothing else changed. The rewritten list, if anything changed, and
/// how many patterns named an own server's former family that none of the
/// profile's bindings carried (left as they were).
pub fn tools(
    tools: &Value,
    renames: &[(String, String)],
    olds: &HashSet<String>,
) -> (Option<Value>, u64) {
    let Some(items) = tools.as_array() else {
        return (None, 0);
    };
    let mut out = Vec::with_capacity(items.len());
    let mut changed = false;
    let mut left = 0;
    for item in items {
        let Some(pattern) = item.as_str() else {
            out.push(item.clone());
            continue;
        };
        let rewritten: Vec<String> = renames
            .iter()
            .filter_map(|(old, new)| tool_name(pattern, old, new))
            .collect();
        if rewritten.is_empty() {
            if olds.contains(family_of(pattern)) {
                left += 1;
            }
            out.push(item.clone());
            continue;
        }
        changed = true;
        for name in rewritten {
            let value = Value::String(name);
            if !out.contains(&value) {
                out.push(value);
            }
        }
    }
    (changed.then_some(Value::Array(out)), left)
}

/// The scope a stored row names.
fn scope_of(scope: &str, team_id: Option<uuid::Uuid>) -> Option<CredentialScope> {
    match (scope, team_id) {
        ("personal", _) => Some(CredentialScope::Personal),
        ("tenant", _) => Some(CredentialScope::Tenant),
        ("team", Some(team_id)) => Some(CredentialScope::Team { team_id }),
        _ => None,
    }
}

/// Run the step, once: what it did, or `None` when it had already run.
/// Every change and the record that it ran are one transaction.
pub async fn run(pool: &PgPool, remote_servers: &[String]) -> Result<Option<Outcome>> {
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
    let mut outcome = Outcome::default();

    // credential_bindings: each own server's provider becomes its family.
    let rows = sqlx::query(
        "SELECT id, owner_user_id, tenant_id, provider, scope, scope_team_id \
         FROM credential_bindings \
         WHERE credential_type = 'secret' AND service_url IS NOT NULL \
         ORDER BY created_at, id FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await
    .context("read the own servers")?;
    let mut families: Families = HashMap::new();
    let mut owners_of_family: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        let id: uuid::Uuid = row.try_get("id").context("credential_bindings.id")?;
        let owner_user_id: String = row.try_get("owner_user_id").context("owner_user_id")?;
        let tenant: String = row.try_get("tenant_id").context("tenant_id")?;
        let provider: String = row.try_get("provider").context("provider")?;
        let scope: String = row.try_get("scope").context("scope")?;
        let team_id: Option<uuid::Uuid> = row.try_get("scope_team_id").context("scope_team_id")?;
        if remote_servers.iter().any(|name| name == &provider) {
            continue;
        }
        let left = |reason: &str| {
            warn!(
                table = "credential_bindings",
                id = %id,
                reason = %reason,
                "An own server's stored name was left as it was"
            );
        };
        let Some(scope) = scope_of(&scope, team_id) else {
            left("its scope does not read");
            outcome.credential_bindings.left += 1;
            continue;
        };
        let Ok(tenant_id) = TenantId::new(tenant.clone()) else {
            left("its tenant does not read");
            outcome.credential_bindings.left += 1;
            continue;
        };
        let owner = scope_owner_id(&scope, &owner_user_id, &tenant_id);
        let family = own_family(&provider, &short_id(&owner));
        sqlx::query("UPDATE credential_bindings SET provider = $2 WHERE id = $1")
            .bind(id)
            .bind(&family)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("rename own server {id}"))?;
        owners_of_family
            .entry(family.clone())
            .or_default()
            .insert(owner);
        families.insert(
            id.to_string(),
            Renamed {
                old: provider,
                new: family,
                owner_user_id,
            },
        );
        outcome.credential_bindings.rewritten += 1;
    }
    for (family, owners) in &owners_of_family {
        if owners.len() > 1 {
            warn!(
                family = %family,
                scopes = owners.len(),
                "Own servers of two scopes share a short id and a name; their tools share the family {family}"
            );
        }
    }
    let olds: HashSet<String> = families.values().map(|r| r.old.clone()).collect();

    // schedules: each chosen binding under its server's new family.
    let rows = sqlx::query(
        "SELECT id, contexts FROM schedules WHERE contexts IS NOT NULL ORDER BY id FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await
    .context("read the schedules")?;
    for row in rows {
        let id: uuid::Uuid = row.try_get("id").context("schedules.id")?;
        let stored: Value = row.try_get("contexts").context("schedules.contexts")?;
        let (rewritten, left) = contexts(&stored, &families);
        if left > 0 {
            warn!(table = "schedules", id = %id, keys = left,
                "A schedule chooses an own server by a name no renamed binding carries; that choice was left as it was");
            outcome.schedules.left += left;
        }
        if let Some(rewritten) = rewritten {
            sqlx::query("UPDATE schedules SET contexts = $2 WHERE id = $1")
                .bind(id)
                .bind(&rewritten)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("rewrite schedule {id}"))?;
            outcome.schedules.rewritten += 1;
        }
    }

    // profiles: each pattern by the profile's own bindings.
    let rows = sqlx::query("SELECT id, tools FROM profiles ORDER BY id FOR UPDATE")
        .fetch_all(&mut *tx)
        .await
        .context("read the profiles")?;
    let bound =
        sqlx::query("SELECT profile_id, binding_id FROM profile_bindings ORDER BY position")
            .fetch_all(&mut *tx)
            .await
            .context("read the profiles' bindings")?;
    let mut bindings_of: HashMap<uuid::Uuid, Vec<String>> = HashMap::new();
    for row in bound {
        let profile: uuid::Uuid = row.try_get("profile_id").context("profile_id")?;
        let binding: uuid::Uuid = row.try_get("binding_id").context("binding_id")?;
        bindings_of
            .entry(profile)
            .or_default()
            .push(binding.to_string());
    }
    for row in rows {
        let id: uuid::Uuid = row.try_get("id").context("profiles.id")?;
        let stored: Value = row.try_get("tools").context("profiles.tools")?;
        let renames: Vec<(String, String)> = bindings_of
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|binding| families.get(binding))
            .map(|r| (r.old.clone(), r.new.clone()))
            .collect();
        let (rewritten, left) = tools(&stored, &renames, &olds);
        if left > 0 {
            warn!(table = "profiles", id = %id, patterns = left,
                "A profile names an own server none of its bindings is; those patterns were left as they were");
            outcome.profiles.left += left;
        }
        if let Some(rewritten) = rewritten {
            sqlx::query("UPDATE profiles SET tools = $2 WHERE id = $1")
                .bind(id)
                .bind(&rewritten)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("rewrite profile {id}"))?;
            outcome.profiles.rewritten += 1;
        }
    }

    // tool_approval_policies: by the policy's binding, else by its person's
    // one own server of that name.
    let rows = sqlx::query(
        "SELECT id, user_sub, tool_name, binding_id FROM tool_approval_policies \
         WHERE revoked_at IS NULL ORDER BY id FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await
    .context("read the standing choices")?;
    for row in rows {
        let id: uuid::Uuid = row.try_get("id").context("tool_approval_policies.id")?;
        let user_sub: String = row.try_get("user_sub").context("user_sub")?;
        let stored: String = row.try_get("tool_name").context("tool_name")?;
        let binding: Option<String> = row.try_get("binding_id").context("binding_id")?;
        if !olds.contains(family_of(&stored)) {
            continue;
        }
        let by_binding = binding
            .as_deref()
            .and_then(|b| families.get(b))
            .and_then(|r| tool_name(&stored, &r.old, &r.new));
        let rewritten = by_binding.or_else(|| {
            let mine: Vec<&Renamed> = families
                .values()
                .filter(|r| r.owner_user_id == user_sub && r.old == family_of(&stored))
                .collect();
            match mine.as_slice() {
                [only] => tool_name(&stored, &only.old, &only.new),
                _ => None,
            }
        });
        match rewritten {
            Some(name) => {
                sqlx::query("UPDATE tool_approval_policies SET tool_name = $2 WHERE id = $1")
                    .bind(id)
                    .bind(&name)
                    .execute(&mut *tx)
                    .await
                    .with_context(|| format!("rewrite standing choice {id}"))?;
                outcome.tool_approval_policies.rewritten += 1;
            }
            None => {
                warn!(table = "tool_approval_policies", id = %id,
                    "A standing choice names an own server that no binding of its person maps to one family; it was left as it was and its tool asks again");
                outcome.tool_approval_policies.left += 1;
            }
        }
    }

    // tool_approval_requests: the open ones, by their binding.
    let rows = sqlx::query(
        "SELECT id, tool_name, binding_id, contexts, sealed FROM tool_approval_requests \
         WHERE status = 'pending' ORDER BY id FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await
    .context("read the open approval requests")?;
    for row in rows {
        let id: uuid::Uuid = row.try_get("id").context("tool_approval_requests.id")?;
        let stored: String = row.try_get("tool_name").context("tool_name")?;
        let binding: Option<String> = row.try_get("binding_id").context("binding_id")?;
        let stored_contexts: Option<Value> = row.try_get("contexts").context("contexts")?;
        let sealed: bool = row.try_get("sealed").context("sealed")?;
        if !olds.contains(family_of(&stored)) {
            continue;
        }
        let left = |reason: &str| {
            warn!(table = "tool_approval_requests", id = %id, reason = %reason,
                "An open approval request names an own server's former tool; it was left as it was");
        };
        let Some(name) = binding
            .as_deref()
            .and_then(|b| families.get(b))
            .and_then(|r| tool_name(&stored, &r.old, &r.new))
        else {
            left("its binding was not renamed");
            outcome.tool_approval_requests.left += 1;
            continue;
        };
        let new_contexts = match &stored_contexts {
            None => None,
            Some(_) if sealed => {
                left("its contexts are sealed under its tenant's key");
                outcome.tool_approval_requests.left += 1;
                continue;
            }
            Some(open) => contexts(open, &families).0.or_else(|| Some(open.clone())),
        };
        sqlx::query(
            "UPDATE tool_approval_requests SET tool_name = $2, contexts = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(&name)
        .bind(&new_contexts)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("rewrite approval request {id}"))?;
        outcome.tool_approval_requests.rewritten += 1;
    }

    tx.commit().await.context("commit the step")?;
    Ok(Some(outcome))
}

/// Run the step at the daemon's start and log, table by table, how many
/// stored names it rewrote and how many it left. A step that fails is logged
/// and the daemon starts: nothing was changed, and the next start runs it
/// again.
pub async fn run_at_start(pool: &PgPool, remote_servers: &[String]) {
    match run(pool, remote_servers).await {
        Ok(Some(outcome)) => {
            for (table, counts) in outcome.tables() {
                info!(
                    step = STEP,
                    table,
                    rewritten = counts.rewritten,
                    left = counts.left,
                    "The data step {STEP} rewrote {} own-server names in {table} to their \
                     scope-suffixed form; {} left as they were",
                    counts.rewritten,
                    counts.left
                );
            }
        }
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

    fn renamed(old: &str, new: &str, owner: &str) -> Renamed {
        Renamed {
            old: old.to_string(),
            new: new.to_string(),
            owner_user_id: owner.to_string(),
        }
    }

    #[test]
    fn a_tool_name_and_a_pattern_take_the_new_family() {
        assert_eq!(
            tool_name("stripe.create_charge", "stripe", "stripe-d7f81700").as_deref(),
            Some("stripe-d7f81700.create_charge")
        );
        assert_eq!(
            tool_name("stripe.*", "stripe", "stripe-d7f81700").as_deref(),
            Some("stripe-d7f81700.*")
        );
        assert_eq!(
            tool_name("stripe", "stripe", "stripe-d7f81700").as_deref(),
            Some("stripe-d7f81700")
        );
        assert_eq!(
            tool_name("stripe-live.x", "stripe", "stripe-d7f81700"),
            None
        );
    }

    #[test]
    fn one_name_chosen_in_two_scopes_becomes_two_keys() {
        let families: Families = HashMap::from([
            ("b1".to_string(), renamed("stripe", "stripe-d7f81700", "u")),
            ("b2".to_string(), renamed("stripe", "stripe-465fa94f", "u")),
            (
                "b3".to_string(),
                renamed("stripe-live", "stripe-live-d7f81700", "u"),
            ),
        ]);
        let stored = json!({
            "stripe": ["b1", "b2"],
            "stripe-live": "b3",
            "github": ["g1"],
        });
        let (rewritten, left) = contexts(&stored, &families);
        assert_eq!(left, 0);
        assert_eq!(
            rewritten.unwrap(),
            json!({
                "stripe-d7f81700": ["b1"],
                "stripe-465fa94f": ["b2"],
                "stripe-live-d7f81700": ["b3"],
                "github": ["g1"],
            })
        );
        // A second run moves nothing.
        let again = json!({ "stripe-d7f81700": ["b1"] });
        assert_eq!(contexts(&again, &families), (None, 0));
        // A former name whose binding was not renamed is left, and counted.
        let stray = json!({ "stripe": ["gone"] });
        assert_eq!(contexts(&stray, &families), (None, 1));
    }

    #[test]
    fn a_profiles_patterns_follow_its_own_bindings() {
        let olds: HashSet<String> = ["stripe".to_string(), "stripe-live".to_string()].into();
        let renames = vec![
            ("stripe".to_string(), "stripe-d7f81700".to_string()),
            (
                "stripe-live".to_string(),
                "stripe-live-d7f81700".to_string(),
            ),
        ];
        let stored = json!(["stripe.*", "stripe-live.create_charge", "mail.send"]);
        let (rewritten, left) = tools(&stored, &renames, &olds);
        assert_eq!(left, 0);
        assert_eq!(
            rewritten.unwrap(),
            json!([
                "stripe-d7f81700.*",
                "stripe-live-d7f81700.create_charge",
                "mail.send"
            ])
        );
        let (none, left) = tools(&json!(["stripe.*"]), &[], &olds);
        assert_eq!((none, left), (None, 1));
    }
}
