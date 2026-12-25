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
//! - A declared webhook was held to the allowlist's hosts alone, under any
//!   mode and on any scheme and port. Each one the list admitted, on the
//!   agent or on a workflow's Agent state that runs it, keeps a rule for its
//!   exact host, scheme and port where no rule above admits it. One the list
//!   did not admit gains nothing and is reported: it is refused. So is one to
//!   an address, which no rule can name (D1 rule 2).
//!
//! The rewrite is made in `manifest_json`, the record; `manifest_yaml` and
//! an agent's `security_policy` are then written again from it, as a save
//! writes them. Each row is written only while it still holds what was
//! read, so a second run, or a second process starting at once, rewrites
//! nothing. The report is one log line per rewritten manifest and one per
//! entry it could not map.

use serde_json::{json, Value};
use sqlx::{PgPool, Row};

use crate::application::output_handler_service::webhook_host_allowed;
use crate::domain::agent::AgentManifest;
use crate::domain::network_policy::{EgressRule, NetworkPolicy};
use crate::domain::policy::{NetworkPolicy as HostList, PolicyMode};

/// The fields of the block an agent's manifest held before.
const OLD_FIELDS: [&str; 3] = ["mode", "allowlist", "denylist"];

/// What a rewrite of one manifest did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentNetworkRewrite {
    /// Whether anything was changed.
    pub changed: bool,
    /// The hosts now admitted on 443 `tls`.
    pub hosts: Vec<String>,
    /// The webhooks given a rule of their own, each its scheme, host and
    /// port. Never the URL, which can carry a credential.
    pub webhooks: Vec<String>,
    /// What maps to no rule, each a sentence.
    pub unmapped: Vec<String>,
}

/// The webhook `handler`, a stored output handler, delivers to.
fn webhook_url(handler: &Value) -> Option<&str> {
    (handler.get("type")?.as_str()? == "webhook")
        .then(|| handler.get("url")?.as_str())
        .flatten()
}

/// Every webhook an Agent state of `workflow`, a stored workflow's
/// `domain_json`, declares: the agent the state names, and the URL.
pub fn state_webhooks(workflow: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    collect_state_webhooks(workflow, &mut found);
    found
}

fn collect_state_webhooks(value: &Value, found: &mut Vec<(String, String)>) {
    match value {
        Value::Object(object) => {
            if object.get("kind").and_then(Value::as_str) == Some("Agent") {
                let agent = object.get("agent").and_then(Value::as_str);
                let url = object.get("output_handler").and_then(webhook_url);
                if let (Some(agent), Some(url)) = (agent, url) {
                    found.push((agent.to_string(), url.to_string()));
                }
            }
            for child in object.values() {
                collect_state_webhooks(child, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_state_webhooks(item, found);
            }
        }
        _ => {}
    }
}

/// Rewrite `manifest`, a stored agent's `manifest_json`, when its network
/// block holds an old field.
pub fn rewrite_manifest(manifest: &mut Value) -> AgentNetworkRewrite {
    rewrite_manifest_with(manifest, &[])
}

/// [`rewrite_manifest`], for an agent whose workflow states also declare
/// the webhooks `states`.
pub fn rewrite_manifest_with(manifest: &mut Value, states: &[String]) -> AgentNetworkRewrite {
    let mut done = AgentNetworkRewrite::default();
    let webhooks: Vec<String> = manifest
        .pointer("/spec/output_handler")
        .and_then(webhook_url)
        .map(str::to_string)
        .into_iter()
        .chain(states.iter().cloned())
        .collect();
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
    let admitted = HostList::new(PolicyMode::Allow, allowlist.clone());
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
    for url in &webhooks {
        keep_webhook(url, &admitted, &mut rules, &mut done);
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

/// Add to `rules` the one that admits the webhook at `url`, when the old
/// list `admitted` its host and no rule there admits it yet.
fn keep_webhook(
    url: &str,
    admitted: &HostList,
    rules: &mut Vec<Value>,
    done: &mut AgentNetworkRewrite,
) {
    let target = reqwest::Url::parse(url).ok().and_then(|parsed| {
        let host = parsed
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let protocol = match parsed.scheme() {
            "https" => "tls",
            "http" => "http",
            _ => return None,
        };
        let shown = format!(
            "{}://{host}:{}",
            parsed.scheme(),
            parsed.port_or_known_default()?
        );
        Some((host, parsed.port_or_known_default()?, protocol, shown))
    });
    let Some((host, port, protocol, shown)) = target else {
        done.unmapped
            .push("its webhook's URL is not an http or https URL, so it is refused".to_string());
        return;
    };
    if !admitted.allows(&host) {
        done.unmapped.push(format!(
            "its webhook to {host} is refused: its allowlist does not name that host, and a webhook is delivered only to a host its agent declares"
        ));
        return;
    }
    let policy = serde_json::from_value::<NetworkPolicy>(json!({ "egress": &*rules }));
    if policy.is_ok_and(|policy| webhook_host_allowed(url, &policy).is_ok()) {
        return;
    }
    let rule = json!({"host": host, "ports": [port], "protocol": protocol});
    match serde_json::from_value::<EgressRule>(rule.clone()) {
        Ok(_) => {
            rules.push(rule);
            done.webhooks.push(shown);
        }
        Err(why) => done.unmapped.push(format!(
            "its webhook to {host} is now refused, and it was admitted before: no rule can name that host: {why}"
        )),
    }
}

/// A stored manifest, rewritten: its JSON, its YAML and its security block.
struct Rewritten {
    json: Value,
    yaml: String,
    security: Value,
    done: AgentNetworkRewrite,
}

/// The webhooks of `tenant`'s Agent states that run the agent `id`, named by
/// its id or by the name in its manifest `read`.
fn webhooks_for(
    states: &[(String, String, String)],
    tenant: &str,
    id: uuid::Uuid,
    read: &Value,
) -> Vec<String> {
    let id = id.to_string();
    let name = read.pointer("/metadata/name").and_then(Value::as_str);
    states
        .iter()
        .filter(|(of, agent, _)| of == tenant && (*agent == id || Some(agent.as_str()) == name))
        .map(|(_, _, url)| url.clone())
        .collect()
}

/// Rewrite `read`, the manifest of the row `what` names, whose workflow
/// states declare `webhooks`. `None` when it holds no old field, or does not
/// read once rewritten, which is logged.
fn rewritten(what: &str, read: &Value, webhooks: &[String]) -> anyhow::Result<Option<Rewritten>> {
    let mut json = read.clone();
    let done = rewrite_manifest_with(&mut json, webhooks);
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
        webhooks = ?done.webhooks,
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
    let mut states: Vec<(String, String, String)> = Vec::new();
    let workflows = sqlx::query(
        "SELECT tenant_id, domain_json FROM workflows WHERE domain_json::text LIKE '%\"webhook\"%'",
    )
    .fetch_all(pool)
    .await?;
    for row in workflows {
        let tenant: String = row.try_get("tenant_id")?;
        let workflow: Value = row.try_get("domain_json")?;
        for (agent, url) in state_webhooks(&workflow) {
            states.push((tenant.clone(), agent, url));
        }
    }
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
        let webhooks = webhooks_for(&states, &tenant, id, &read);
        let Some(new) = rewritten(&what, &read, &webhooks)? else {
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
        "SELECT agent_id, tenant_id, version, manifest_json FROM agent_versions \
         WHERE jsonb_exists_any(manifest_json::jsonb #> '{spec,security,network}', $1)",
    )
    .bind(&old)
    .fetch_all(pool)
    .await?;
    for row in versions {
        let id: uuid::Uuid = row.try_get("agent_id")?;
        let tenant: String = row.try_get("tenant_id")?;
        let version: String = row.try_get("version")?;
        let read: Value = row.try_get("manifest_json")?;
        let what = format!("version {version} of agent {id}");
        let webhooks = webhooks_for(&states, &tenant, id, &read);
        let Some(new) = rewritten(&what, &read, &webhooks)? else {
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
