// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Stored workflows' `network_mode`, rewritten at the daemon's start
//!
//! AEGIS ADR-169 D10 and its Updates of 2026-12-19. `network_mode` is gone
//! from the ContainerRun and ParallelContainerRun step. A workflow stored
//! before that is a tenant record, so it moves forward. Once the schema
//! migrations are applied, every stored workflow still naming it is
//! rewritten:
//!
//! - `network_mode: egress` becomes `network: {egress: [{any_public_host:
//!   true, ports: [443]}]}`, today's reach on 443. Beside it goes a
//!   concrete `ssh` rule on 22 for the ssh host the workflow's tenant's
//!   repository bindings name, when they name one. A run reaches one host
//!   per raw TCP port (D7), so bindings naming several ssh hosts map to none
//!   on 22, and that is reported.
//!
//!   A row of `network_any_public_host_grants` (`granted_by` [`GRANTED_BY`])
//!   pairs the workflow with each context it ran under, and with its
//!   tenant's own context.
//! - `network_mode: none`, or no value, becomes no block: no network.
//! - Any other value is left as it was. The workflow is reported, and it
//!   cannot be read until it is changed.
//!
//! The stored workflow is rewritten in `domain_json`, its record. Its
//! `yaml_source` and `temporal_def_json` are then written again from that
//! record, as a save writes them. Each rewrite is written only while the
//! row still holds what was read, so a second run, or a second process
//! starting at once, rewrites nothing. The report is one log line per
//! rewritten workflow and per grant row, and one per use it could not map.

use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};

use crate::application::run_context::TenantRunContexts;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::Workflow;
use crate::infrastructure::workflow_parser::WorkflowParser;

/// The `granted_by` of the grant rows this migration writes.
pub const GRANTED_BY: &str = "migration:adr-169-d10";

/// What a rewrite of one workflow's record did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkModeRewrite {
    /// Whether a step was given `any_public_host`, so the workflow needs a
    /// grant.
    pub any_public_host: bool,
    /// The step uses it could not map, each a sentence naming the step.
    pub unmapped: Vec<String>,
    /// Whether anything was changed.
    pub changed: bool,
}

/// The ssh hosts of `urls`, repository URLs of the `git@host:path` form,
/// each once, in lower case.
pub fn ssh_hosts<'a>(urls: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut hosts: Vec<String> = urls
        .into_iter()
        .filter_map(|url| url.trim().strip_prefix("git@")?.split_once(':'))
        .map(|(host, _)| host.to_ascii_lowercase())
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

/// The network block an `egress` step is given: 443 to any public host,
/// and 22 to the one ssh host, where there is exactly one.
pub fn egress_policy(ssh_hosts: &[String]) -> Value {
    let mut egress = vec![json!({"any_public_host": true, "ports": [443]})];
    if let [host] = ssh_hosts {
        egress.push(json!({"host": host, "ports": [22], "protocol": "ssh"}));
    }
    json!({ "egress": egress })
}

/// Rewrite every step of `record`, a stored workflow's `domain_json`, that
/// names `network_mode`. A step is an object holding `image` beside it.
pub fn rewrite_record(record: &mut Value, ssh_hosts: &[String]) -> NetworkModeRewrite {
    let mut done = NetworkModeRewrite::default();
    rewrite_value(record, ssh_hosts, &mut done);
    done
}

fn rewrite_value(value: &mut Value, ssh_hosts: &[String], done: &mut NetworkModeRewrite) {
    match value {
        Value::Object(object) => {
            if object.contains_key("network_mode") && object.contains_key("image") {
                rewrite_step(object, ssh_hosts, done);
            }
            for child in object.values_mut() {
                rewrite_value(child, ssh_hosts, done);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_value(item, ssh_hosts, done);
            }
        }
        _ => {}
    }
}

fn rewrite_step(
    step: &mut Map<String, Value>,
    ssh_hosts: &[String],
    done: &mut NetworkModeRewrite,
) {
    let name = step
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("a step")
        .to_string();
    match step.get("network_mode").cloned().unwrap_or(Value::Null) {
        Value::Null => {
            step.remove("network_mode");
            done.changed = true;
        }
        Value::String(mode) if mode == "none" => {
            step.remove("network_mode");
            done.changed = true;
        }
        Value::String(mode) if mode == "egress" => {
            step.remove("network_mode");
            step.insert("network".to_string(), egress_policy(ssh_hosts));
            done.changed = true;
            done.any_public_host = true;
            match ssh_hosts {
                [] => done.unmapped.push(format!(
                    "step {name}'s egress reached port 22, and its tenant's repository \
                     bindings name no ssh host: it is given 443 alone"
                )),
                [_] => {}
                several => done.unmapped.push(format!(
                    "step {name}'s egress reached port 22, and its tenant's repository \
                     bindings name {} ssh hosts ({}); a run reaches one host per raw TCP \
                     port, so it is given 443 alone",
                    several.len(),
                    several.join(", ")
                )),
            }
        }
        other => done.unmapped.push(format!(
            "step {name} names network_mode {other}, which maps to no network policy; it is \
             left as it was"
        )),
    }
}

/// The contexts a stored workflow's grant pairs it with: each one its runs
/// ran under, and its tenant's own.
async fn grant_contexts(
    pool: &PgPool,
    tenants: &dyn TenantRunContexts,
    workflow_id: uuid::Uuid,
    tenant_id: &TenantId,
) -> anyhow::Result<Vec<String>> {
    let mut contexts: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT security_context_name FROM workflow_executions \
         WHERE workflow_id = $1 AND security_context_name IS NOT NULL",
    )
    .bind(workflow_id)
    .fetch_all(pool)
    .await?;
    // A run no person started takes its tenant's own tier context (AEGIS
    // ADR-169 D2); the consumer pool has none.
    if !tenant_id.is_consumer() {
        let context = tenants
            .tenant_context(tenant_id)
            .await
            .map_err(|why| anyhow::anyhow!("workflow {workflow_id}: {why}"))?;
        contexts.push(context);
    }
    contexts.sort();
    contexts.dedup();
    Ok(contexts)
}

/// Rewrite every stored workflow naming `network_mode`, and grant each one
/// given `any_public_host` on its contexts. Returns how many workflows were
/// rewritten.
pub async fn run(pool: &PgPool, tenants: &dyn TenantRunContexts) -> anyhow::Result<usize> {
    let rows = sqlx::query(
        "SELECT id, tenant_id, domain_json FROM workflows \
         WHERE domain_json::text LIKE '%\"network_mode\"%'",
    )
    .fetch_all(pool)
    .await?;
    let mut rewritten = 0;
    for row in rows {
        let id: uuid::Uuid = row.get("id");
        let tenant: String = row.get("tenant_id");
        let read: Value = row.get("domain_json");
        let tenant_id = TenantId::new(tenant.clone())
            .map_err(|e| anyhow::anyhow!("workflow {id}: its tenant {tenant:?}: {e}"))?;
        let urls: Vec<String> =
            sqlx::query_scalar("SELECT repo_url FROM git_repo_bindings WHERE tenant_id = $1")
                .bind(&tenant)
                .fetch_all(pool)
                .await?;
        let hosts = ssh_hosts(urls.iter().map(String::as_str));
        let mut record = read.clone();
        let done = rewrite_record(&mut record, &hosts);
        for unmapped in &done.unmapped {
            tracing::warn!(workflow_id = %id, tenant_id = %tenant, "network_mode migration: workflow {id}: {unmapped}");
        }
        if !done.changed {
            continue;
        }
        let workflow: Workflow = match serde_json::from_value(record.clone()) {
            Ok(workflow) => workflow,
            Err(e) => {
                tracing::warn!(
                    workflow_id = %id,
                    error = %e,
                    "network_mode migration: workflow {id} does not read once rewritten; it is left as it was"
                );
                continue;
            }
        };
        let yaml_source = WorkflowParser::to_yaml(&workflow)
            .map_err(|e| anyhow::anyhow!("workflow {id}: its YAML: {e}"))?;
        let temporal =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                &workflow, &tenant_id,
            )
            .map_err(|e| anyhow::anyhow!("workflow {id}: its Temporal definition: {e}"))?;
        let temporal = serde_json::to_value(temporal)?;
        let written = sqlx::query(
            "UPDATE workflows SET domain_json = $2, yaml_source = $3, temporal_def_json = $4, \
             updated_at = NOW() WHERE id = $1 AND domain_json = $5",
        )
        .bind(id)
        .bind(&record)
        .bind(&yaml_source)
        .bind(&temporal)
        .bind(&read)
        .execute(pool)
        .await?
        .rows_affected();
        if written == 0 {
            continue;
        }
        rewritten += 1;
        tracing::info!(
            workflow_id = %id,
            tenant_id = %tenant,
            any_public_host = done.any_public_host,
            ssh_hosts = ?hosts,
            "network_mode migration: rewrote workflow {id}'s network_mode to network policies"
        );
        if !done.any_public_host {
            continue;
        }
        for context in grant_contexts(pool, tenants, id, &tenant_id).await? {
            sqlx::query(
                "INSERT INTO network_any_public_host_grants (context_name, workflow_id, granted_by) \
                 VALUES ($1, $2, $3) ON CONFLICT (context_name, workflow_id) DO NOTHING",
            )
            .bind(&context)
            .bind(id)
            .bind(GRANTED_BY)
            .execute(pool)
            .await?;
            tracing::info!(
                workflow_id = %id,
                context = %context,
                "network_mode migration: granted workflow {id} any_public_host on security context {context}"
            );
        }
    }
    Ok(rewritten)
}
