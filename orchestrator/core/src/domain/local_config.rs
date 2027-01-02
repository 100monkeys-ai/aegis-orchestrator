// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The configuration file a node started with, as it may leave the node
//! (AEGIS ADR-073 section 5b).
//!
//! The file can hold a literal credential anywhere, and the name of a field
//! does not tell. So a value is hidden unless its place is one of
//! `SETTINGS` or `ADDRESSES`: a setting nobody added there is hidden, not
//! shown. The file is cleaned when it is read, and its text is not kept.
//!
//! - Switches (`true`, `false`) and empty values are shown everywhere.
//! - A setting is shown when it is a number or a short plain text.
//! - An address is shown as its scheme, host and port alone.
//! - A reference (`env:...`, `secret:...`) is told as one, without its name.
//! - Comments are left out, and so is a name that is no plain word.
//!
//! What this does not hide: the name of a field, when it is written in
//! letters, digits, `_` and `-` alone, and a plain text in the place of a
//! listed setting, such as a node's region.

use chrono::{DateTime, Utc};
use serde_yaml::{Mapping, Value};

use crate::domain::secrets::{redact_url, secret_reference};

/// Stands for a value that stays on the node.
pub const HIDDEN: &str = "[HIDDEN]";
const FROM_THE_ENVIRONMENT: &str = "[FROM THE ENVIRONMENT]";
const FROM_THE_SECRET_STORE: &str = "[FROM THE SECRET STORE]";

/// The longest text shown.
const LONGEST: usize = 200;

/// The places whose value is a plain setting. `[]` is any item of a list.
const SETTINGS: &[&str] = &[
    "apiVersion",
    "kind",
    "metadata.name",
    "metadata.version",
    "spec.node.id",
    "spec.node.type",
    "spec.node.region",
    "spec.node.tags[]",
    "spec.node.resources.cpu_cores",
    "spec.node.resources.memory_gb",
    "spec.node.resources.disk_gb",
    "spec.node.resources.disk_reserve_gb",
    "spec.node.resources.gpu_count",
    "spec.node.resources.vram_gb",
    "spec.image_tag",
    "spec.max_execution_list_limit",
    "spec.llm_providers[].name",
    "spec.llm_providers[].type",
    "spec.llm_providers[].models[].alias",
    "spec.llm_providers[].models[].model",
    "spec.llm_providers[].models[].capabilities[]",
    "spec.llm_providers[].models[].context_window",
    "spec.llm_providers[].models[].cost_per_1k_tokens",
    "spec.llm_providers[].models[].max_output_tokens",
    "spec.llm_providers[].models[].temperature",
    "spec.llm_providers[].models[].fallback_alias",
    "spec.llm_providers[].models[].attempt_timeout_secs",
    "spec.llm_selection.strategy",
    "spec.llm_selection.default_provider",
    "spec.llm_selection.fallback_provider",
    "spec.llm_selection.max_retries",
    "spec.llm_selection.retry_delay_ms",
    "spec.runtime.bootstrap_script",
    "spec.runtime.default_isolation",
    "spec.runtime.container_socket_path",
    "spec.runtime.nfs_server_host",
    "spec.runtime.nfs_port",
    "spec.runtime.nfs_mountport",
    "spec.runtime.runtime_registry_path",
    "spec.runtime.fuse_mount_prefix",
    "spec.runtime.file_service_socket",
    "spec.runtime.retained_container_ttl_hours",
    "spec.network.bind_address",
    "spec.network.port",
    "spec.network.grpc_port",
    "spec.network.heartbeat_interval_seconds",
    "spec.network_layer.subnet_pool",
    "spec.observability.logging.level",
    "spec.observability.logging.min_level",
    "spec.observability.logging.format",
    "spec.observability.logging.otlp_protocol",
    "spec.observability.logging.service_name",
    "spec.observability.logging.batch.max_queue_size",
    "spec.observability.logging.batch.scheduled_delay_ms",
    "spec.observability.logging.batch.max_export_batch_size",
    "spec.observability.logging.batch.export_timeout_ms",
    "spec.observability.metrics.bind_address",
    "spec.observability.metrics.port",
    "spec.observability.metrics.path",
    "spec.storage.backend",
    "spec.storage.nfs_port",
    "spec.storage.local_host.mount_point",
    "spec.storage.opendal.provider",
    "spec.storage.git.step_network",
    "spec.storage.seaweedfs.mount_point",
    "spec.storage.seaweedfs.default_ttl_hours",
    "spec.storage.seaweedfs.default_size_limit_mb",
    "spec.storage.seaweedfs.max_size_limit_mb",
    "spec.storage.seaweedfs.max_ttl_hours",
    "spec.storage.seaweedfs.gc_interval_minutes",
    "spec.storage.seaweedfs.s3_region",
    "spec.builtin_dispatchers[].name",
    "spec.builtin_dispatchers[].capabilities[].name",
    "spec.database.max_connections",
    "spec.database.connect_timeout_seconds",
    "spec.temporal.namespace",
    "spec.temporal.task_queue",
    "spec.temporal.max_connection_retries",
    "spec.secrets.backend.auth_method",
    "spec.seal.token_ttl_seconds",
    "spec.cluster.role",
    "spec.cluster.cluster_grpc_port",
    "spec.cluster.heartbeat_interval_secs",
    "spec.cluster.token_refresh_margin_secs",
    "spec.cluster.stale_threshold_secs",
    "spec.cluster.sweep_interval_secs",
    "spec.cluster.membership.vrack_address",
    "spec.cluster.membership.lease_renew_secs",
    "spec.cluster.membership.lease_ttl_secs",
    "spec.cluster.membership.probe_interval_ms",
    "spec.cluster.membership.probe_failures_to_suspect",
    "spec.cluster.membership.drain_timeout_secs",
    "spec.cluster.membership.max_executions",
    "spec.cluster.membership.member_node_id",
    "spec.security_contexts[].name",
    "spec.security_contexts[].deny_list[]",
    "spec.security_contexts[].capabilities[].tool_pattern",
    "spec.security_contexts[].capabilities[].rate_limit.calls",
    "spec.security_contexts[].capabilities[].rate_limit.per_seconds",
    "spec.security_contexts[].capabilities[].max_response_size",
    "spec.security_contexts[].capabilities[].max_concurrent",
    "spec.event_bus.capacity",
    "spec.request_bodies.without_place_bytes",
    "spec.request_bodies.places_outside",
    "spec.request_bodies.places_inside",
    "spec.request_bodies.places_per_address",
    "spec.request_bodies.places_per_inside_address",
    "spec.request_bodies.places_for_runs",
    "spec.request_bodies.places_per_customer",
    "spec.request_bodies.place_wait_secs",
    "spec.request_bodies.complete_within_secs",
    "spec.http_connections.per_address",
    "spec.http_connections.headers_within_secs",
    "spec.ci.cache.max_bytes_per_tenant",
    "spec.ci.cache.evict_after_days",
    "spec.iam.jwks_cache_ttl_seconds",
    "spec.iam.realms[].slug",
    "spec.iam.realms[].kind",
    "spec.iam.realms[].audience",
    "spec.goals.max_continuations",
    "spec.goals.lifetime_seconds",
    "spec.goals.met_min_score",
    "spec.goals.met_min_confidence",
    "spec.goals.cannot_be_met_max_feasibility",
];

/// The places whose value is an address the node connects to or is reached at.
const ADDRESSES: &[&str] = &[
    "spec.llm_providers[].endpoint",
    "spec.runtime.orchestrator_url",
    "spec.runtime.fuse_daemon_endpoint",
    "spec.network.orchestrator_endpoint",
    "spec.observability.logging.otlp_endpoint",
    "spec.storage.seaweedfs.filer_url",
    "spec.storage.seaweedfs.s3_endpoint",
    "spec.database.url",
    "spec.temporal.address",
    "spec.temporal.worker_http_endpoint",
    "spec.cortex.grpc_url",
    "spec.secrets.backend.address",
    "spec.cluster.controller.endpoint",
    "spec.cluster.peers[]",
    "spec.cluster.relay_coordinator_endpoint",
    "spec.cluster.ingress.public_endpoint",
    "spec.iam.realms[].issuer_url",
    "spec.iam.realms[].jwks_uri",
    "spec.seal_gateway.url",
    "spec.zaru.public_url",
];

/// A node's configuration file without its secrets, and when the node read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalConfig {
    content: String,
    loaded_at: DateTime<Utc>,
}

impl LocalConfig {
    /// What may leave the node of the configuration file `yaml`.
    pub fn of_file(yaml: &str, loaded_at: DateTime<Utc>) -> Self {
        // The error of a file that does not read may quote it.
        let content = serde_yaml::from_str::<Value>(yaml)
            .ok()
            .and_then(|file| serde_yaml::to_string(&cleaned(&file, "")).ok())
            .unwrap_or_else(|| format!("\"{HIDDEN}\"\n"));
        Self { content, loaded_at }
    }

    /// The file of another node, which cleaned it before it sent it.
    pub fn from_peer(content: String, loaded_at: DateTime<Utc>) -> Self {
        Self { content, loaded_at }
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn loaded_at(&self) -> DateTime<Utc> {
        self.loaded_at
    }
}

fn cleaned(value: &Value, place: &str) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(_) if SETTINGS.contains(&place) => value.clone(),
        Value::String(text) => Value::String(cleaned_text(text, place)),
        Value::Sequence(items) => {
            let place = format!("{place}[]");
            Value::Sequence(items.iter().map(|item| cleaned(item, &place)).collect())
        }
        Value::Mapping(fields) => Value::Mapping(cleaned_fields(fields, place)),
        Value::Number(_) | Value::Tagged(_) => HIDDEN.into(),
    }
}

fn cleaned_fields(fields: &Mapping, place: &str) -> Mapping {
    let mut out = Mapping::new();
    let mut hidden = 0;
    for (name, value) in fields {
        let name = match name.as_str().filter(|name| is_a_word(name)) {
            Some(name) => name.to_string(),
            None => {
                hidden += 1;
                format!("{HIDDEN} {hidden}")
            }
        };
        let place = match place {
            "" => name.clone(),
            _ => format!("{place}.{name}"),
        };
        let value = cleaned(value, &place);
        out.insert(name.into(), value);
    }
    out
}

/// Whether `name` is written as the fields of the file are. It holds no `.`
/// and no `[`, so that no name is taken for a place further down.
fn is_a_word(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn cleaned_text(text: &str, place: &str) -> String {
    if let Some(reference) = secret_reference(text) {
        return if reference.starts_with("env:") {
            FROM_THE_ENVIRONMENT.to_string()
        } else {
            FROM_THE_SECRET_STORE.to_string()
        };
    }
    if SETTINGS.contains(&place) && is_plain(text) {
        return text.to_string();
    }
    if ADDRESSES.contains(&place) {
        if let Some(address) = scheme_host_and_port(text) {
            return address;
        }
    }
    HIDDEN.to_string()
}

fn is_plain(text: &str) -> bool {
    text.len() <= LONGEST
        && !text.contains("://")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " ._:/*,-".contains(c))
}

/// `None` for a text that is no address, or one that could be read as two.
fn scheme_host_and_port(text: &str) -> Option<String> {
    // Read after the user and the password are out of it.
    let address = redact_url(text);
    let with_scheme = address.contains("://");
    let read = if with_scheme {
        address
    } else {
        format!("tcp://{address}")
    };
    let url = url::Url::parse(&read).ok()?;
    let host = url.host_str().filter(|host| !host.is_empty())?;
    let mut shown = String::new();
    if with_scheme {
        shown.push_str(url.scheme());
        shown.push_str("://");
    }
    shown.push_str(host);
    if let Some(port) = url.port() {
        shown.push_str(&format!(":{port}"));
    }
    Some(shown)
}
