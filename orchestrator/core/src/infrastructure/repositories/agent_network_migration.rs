// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Stored agents' network blocks, rewritten at the daemon's start
//!
//! AEGIS ADR-169 D10. An agent's `spec.security.network` was `{mode,
//! allowlist, denylist}`. Its container was never held to it: it reached the
//! orchestrator's dispatch endpoint and nothing else. Only the webhooks the
//! agent declares were (zaru ITEM-1473). It is now the network policy every
//! other workload declares. A stored agent is a tenant record, so it moves
//! forward. Once the schema migrations are applied, every row of `agents`
//! and `agent_versions` still holding an old field is rewritten:
//!
//! - `mode: allow`, the default, with an allowlist becomes one `tls` rule on
//!   443 for each host it names. An entry no rule can name (a bare `*`, an
//!   address, a URL) is left out and reported.
//! - Every other block becomes no block: no egress. A list that was not in
//!   force under its mode, and any denylist, is reported.
//!
//! The rewrite is made in `manifest_json`, the record; `manifest_yaml` and
//! an agent's `security_policy` are then written again from it, as a save
//! writes them. Each row is written only while it still holds what was
//! read, so a second run, or a second process starting at once, rewrites
//! nothing. The report is one log line per rewritten manifest and one per
//! entry it could not map.

use serde_json::{json, Value};
use sqlx::{PgPool, Row};

use crate::domain::agent::AgentManifest;
use crate::domain::network_policy::EgressRule;

/// The fields of the block an agent's manifest held before.
const OLD_FIELDS: [&str; 3] = ["mode", "allowlist", "denylist"];

/// What a rewrite of one manifest did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentNetworkRewrite {
    /// Whether anything was changed.
    pub changed: bool,
    /// The hosts now admitted on 443 `tls`.
    pub hosts: Vec<String>,
    /// What maps to no rule, each a sentence.
    pub unmapped: Vec<String>,
}

/// Rewrite `manifest`, a stored agent's `manifest_json`, when its network
/// block holds an old field.
pub fn rewrite_manifest(manifest: &mut Value) -> AgentNetworkRewrite {
    let mut done = AgentNetworkRewrite::default();
    let Some(security) = manifest
        .pointer_mut("/spec/security")
        .and_then(Value::as_object_mut)
    else {
        return done;
    };
    let Some(old) = security
        .get("network")
        .and_then(Value::as_object)
        .filter(|network| OLD_FIELDS.iter().any(|field| network.contains_key(*field)))
        .cloned()
    else {
        return done;
    };
    done.changed = true;
    let mode = old.get("mode").and_then(Value::as_str).unwrap_or("allow");
    let listed = |field: &str| -> Vec<String> {
        old.get(field)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|entry| entry.trim().to_ascii_lowercase())
            .collect()
    };
    let allowlist = listed("allowlist");
    let mut rules: Vec<Value> = Vec::new();
    if mode == "allow" {
        for host in allowlist {
            if done.hosts.contains(&host) {
                continue;
            }
            let rule = json!({"host": host, "ports": [443], "protocol": "tls"});
            match serde_json::from_value::<EgressRule>(rule.clone()) {
                Ok(_) => {
                    rules.push(rule);
                    done.hosts.push(host);
                }
                Err(why) => done.unmapped.push(format!(
                    "allowlist entry {host:?} names no host a rule can admit, so it is left out: {why}"
                )),
            }
        }
    } else if !allowlist.is_empty() {
        done.unmapped.push(format!(
            "its allowlist ({}) was not in force under mode {mode:?}, so it admits nothing",
            allowlist.join(", ")
        ));
    }
    let denylist = listed("denylist");
    if !denylist.is_empty() {
        done.unmapped.push(format!(
            "its denylist ({}) is dropped: a network policy only admits, and what it does not name is refused",
            denylist.join(", ")
        ));
    }
    if rules.is_empty() {
        security.remove("network");
    } else {
        security.insert("network".to_string(), json!({ "egress": rules }));
    }
    done
}

/// A stored manifest, rewritten: its JSON, its YAML and its security block.
struct Rewritten {
    json: Value,
    yaml: String,
    security: Value,
    done: AgentNetworkRewrite,
}

/// Rewrite `read`, the manifest of the row `what` names. `None` when it
/// holds no old field, or does not read once rewritten, which is logged.
fn rewritten(what: &str, read: &Value) -> anyhow::Result<Option<Rewritten>> {
    let mut json = read.clone();
    let done = rewrite_manifest(&mut json);
    if !done.changed {
        return Ok(None);
    }
    let manifest: AgentManifest = match serde_json::from_value(json.clone()) {
        Ok(manifest) => manifest,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "agent network migration: {what} does not read once rewritten; it is left as it was"
            );
            return Ok(None);
        }
    };
    Ok(Some(Rewritten {
        yaml: serde_yaml::to_string(&manifest)?,
        security: serde_json::to_value(&manifest.spec.security)?,
        json,
        done,
    }))
}

fn report(what: &str, done: &AgentNetworkRewrite) {
    tracing::info!(
        hosts = ?done.hosts,
        "agent network migration: rewrote {what}'s network block to a network policy"
    );
    for unmapped in &done.unmapped {
        tracing::warn!("agent network migration: {what}: {unmapped}");
    }
}

/// Rewrite every stored agent manifest whose network block holds an old
/// field. Returns how many were rewritten, versions included.
pub async fn run(pool: &PgPool) -> anyhow::Result<usize> {
    let old: Vec<String> = OLD_FIELDS.iter().map(|field| field.to_string()).collect();
    let mut count = 0;
    let agents = sqlx::query(
        "SELECT id, tenant_id, manifest_json FROM agents \
         WHERE jsonb_exists_any(manifest_json::jsonb #> '{spec,security,network}', $1)",
    )
    .bind(&old)
    .fetch_all(pool)
    .await?;
    for row in agents {
        let id: uuid::Uuid = row.try_get("id")?;
        let tenant: String = row.try_get("tenant_id")?;
        let read: Value = row.try_get("manifest_json")?;
        let what = format!("agent {id} of tenant {tenant}");
        let Some(new) = rewritten(&what, &read)? else {
            continue;
        };
        let written = sqlx::query(
            "UPDATE agents SET manifest_json = $2, manifest_yaml = $3, security_policy = $4 \
             WHERE id = $1 AND manifest_json::jsonb = $5::jsonb",
        )
        .bind(id)
        .bind(&new.json)
        .bind(&new.yaml)
        .bind(&new.security)
        .bind(&read)
        .execute(pool)
        .await?
        .rows_affected();
        if written > 0 {
            count += 1;
            report(&what, &new.done);
        }
    }
    let versions = sqlx::query(
        "SELECT agent_id, version, manifest_json FROM agent_versions \
         WHERE jsonb_exists_any(manifest_json::jsonb #> '{spec,security,network}', $1)",
    )
    .bind(&old)
    .fetch_all(pool)
    .await?;
    for row in versions {
        let id: uuid::Uuid = row.try_get("agent_id")?;
        let version: String = row.try_get("version")?;
        let read: Value = row.try_get("manifest_json")?;
        let what = format!("version {version} of agent {id}");
        let Some(new) = rewritten(&what, &read)? else {
            continue;
        };
        let written = sqlx::query(
            "UPDATE agent_versions SET manifest_json = $3, manifest_yaml = $4 \
             WHERE agent_id = $1 AND version = $2 AND manifest_json::jsonb = $5::jsonb",
        )
        .bind(id)
        .bind(&version)
        .bind(&new.json)
        .bind(&new.yaml)
        .bind(&read)
        .execute(pool)
        .await?
        .rows_affected();
        if written > 0 {
            count += 1;
            report(&what, &new.done);
        }
    }
    Ok(count)
}
