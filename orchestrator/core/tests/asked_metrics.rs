// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The metrics others ask core for are names core still emits
//! (aegis-architecture ITEM-340). A rule or a graph on a name nothing emits
//! stays silent for ever, so a renamed metric must fail here and not there.

use std::collections::BTreeSet;
use std::path::Path;

use aegis_orchestrator_core::infrastructure::cluster::overview::METRIC_SERIES;

/// What the alert rules and dashboards of aegis-platform-deployment ask for:
/// the `aegis-runtime` lines of its
/// `podman/pods/observability/served-metrics.txt`, without `_bucket`. A
/// metric renamed here is renamed there too.
const ASKED: &[&str] = &[
    "aegis_agent_lifecycle_operations_total",
    "aegis_billing_comparison_last_success_timestamp_seconds",
    "aegis_billing_differences",
    "aegis_cluster_health_status",
    "aegis_cluster_heartbeat_age_seconds",
    "aegis_cluster_peers",
    "aegis_event_bus_delivery_failures_total",
    "aegis_event_bus_events_dropped_total",
    "aegis_event_bus_published_total",
    "aegis_event_bus_subscriber_lag",
    "aegis_execution_active",
    "aegis_execution_duration_seconds",
    "aegis_execution_iterations_total",
    "aegis_executions_total",
    "aegis_grpc_request_duration_seconds",
    "aegis_grpc_requests_total",
    "aegis_health_sweeper_transitions_total",
    "aegis_http_request_duration_seconds",
    "aegis_http_requests_total",
    "aegis_judge_start_failures_total",
    "aegis_nfs_bytes_read_total",
    "aegis_nfs_bytes_written_total",
    "aegis_nfs_listener_up",
    "aegis_nfs_operation_duration_seconds",
    "aegis_nfs_operations_total",
    "aegis_nfs_path_traversal_blocked_total",
    "aegis_nfs_policy_violations_total",
    "aegis_nfs_unauthorized_access_attempts_total",
    "aegis_node_info",
    "aegis_platform_listener_up",
    "aegis_seal_policy_violations_total",
    "aegis_seal_sessions_active",
    "aegis_seal_signature_failures_total",
    "aegis_stimuli_ingested_total",
    "aegis_stimuli_rejected_total",
    "aegis_stimulus_routing_duration_seconds",
    "aegis_swarm_cascade_cancellations_total",
    "aegis_swarm_child_spawns_total",
    "aegis_swarm_lock_contentions_total",
    "aegis_swarms_active",
    "aegis_volumes_active",
    "aegis_volumes_deleting",
    "aegis_volumes_deleting_oldest_age_seconds",
    "aegis_workflow_executions_active",
    "aegis_workflow_executions_total",
];

/// The program text of every crate's `src/`, without this test.
fn sources(dir: &Path, into: &mut String) {
    for entry in std::fs::read_dir(dir).expect("a readable directory") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            sources(&path, into);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            into.push_str(&std::fs::read_to_string(&path).expect("a readable source file"));
        }
    }
}

#[test]
fn every_metric_others_ask_for_is_emitted() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut text = String::new();
    for krate in ["cli", "orchestrator/core", "orchestrator/swarm"] {
        sources(&root.join(krate).join("src"), &mut text);
    }

    let mut asked: BTreeSet<&str> = ASKED.iter().copied().collect();
    for (_, promql) in METRIC_SERIES {
        asked.extend(
            promql
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|word| word.starts_with("aegis_")),
        );
    }
    let missing: Vec<&str> = asked
        .into_iter()
        .filter(|name| !text.contains(&format!("\"{name}\"")))
        .collect();
    assert!(
        missing.is_empty(),
        "asked for and emitted nowhere: {missing:?}"
    );
}
