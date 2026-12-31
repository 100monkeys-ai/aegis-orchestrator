// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Integration tests that share one program.
//!
//! Cargo makes one program of each file in `tests/` and links the whole
//! workspace into every one. With 189 of them that was most of the eleven
//! minutes CI spent building its tests (ITEM-231). A file named below is a
//! module of this program and stays where it is.
//!
//! To add one: name it here, and in `test` at the top of `Cargo.toml` with
//! `test = false`, so `cargo test` does not build it a second time on its own.
//! `cargo test --test <file>` still does. A file named in neither place is a
//! program of its own, as before.
//!
//! Only a file that shares nothing with its process belongs here: no change
//! to the environment or the working directory, no tracing subscriber or panic
//! hook, no database or container engine. `joined_files_share_no_process_state`
//! refuses the rest.

#[path = "../action_state_kind_tests.rs"]
mod action_state_kind_tests;
#[path = "../aegis_builtin_latest_only_archive.rs"]
mod aegis_builtin_latest_only_archive;
#[path = "../aegis_builtin_latest_only_schedule.rs"]
mod aegis_builtin_latest_only_schedule;
#[path = "../aegis_builtin_latest_only_status.rs"]
mod aegis_builtin_latest_only_status;
#[path = "../agent_domain_tests.rs"]
mod agent_domain_tests;
#[path = "../agent_network_migration_tests.rs"]
mod agent_network_migration_tests;
#[path = "../agent_program_tests.rs"]
mod agent_program_tests;
#[path = "../any_public_host_tests.rs"]
mod any_public_host_tests;
#[path = "../asked_metrics.rs"]
mod asked_metrics;
#[path = "../binding_volume_budget_tests.rs"]
mod binding_volume_budget_tests;
#[path = "../canvas_domain_tests.rs"]
mod canvas_domain_tests;
#[path = "../canvas_git_write_tests.rs"]
mod canvas_git_write_tests;
#[path = "../carbon_forge_tree_start_tests.rs"]
mod carbon_forge_tree_start_tests;
#[path = "../carbon_pipelines_tests.rs"]
mod carbon_pipelines_tests;
#[path = "../consensus_strategy_tests.rs"]
mod consensus_strategy_tests;
#[path = "../container_step_repository_tests.rs"]
mod container_step_repository_tests;
#[path = "../context_binding_selection_tests.rs"]
mod context_binding_selection_tests;
#[path = "../context_workflow_start_tests.rs"]
mod context_workflow_start_tests;
#[path = "../credential_binding_reach_tests.rs"]
mod credential_binding_reach_tests;
#[path = "../credential_cloudflare_connection_tests.rs"]
mod credential_cloudflare_connection_tests;
#[path = "../credential_service_oauth_tests.rs"]
mod credential_service_oauth_tests;
#[path = "../deny_by_default_orchestrator_2_attestation.rs"]
mod deny_by_default_orchestrator_2_attestation;
#[path = "../domain_events_tests.rs"]
mod domain_events_tests;
#[path = "../edge_mode_grpc.rs"]
mod edge_mode_grpc;
#[path = "../edge_placed_runner.rs"]
mod edge_placed_runner;
#[path = "../edge_run_placed_services.rs"]
mod edge_run_placed_services;
#[path = "../edge_run_sockets.rs"]
mod edge_run_sockets;
#[path = "../edge_runs_wire.rs"]
mod edge_runs_wire;
#[path = "../execution_domain_tests.rs"]
mod execution_domain_tests;
#[path = "../execution_events_intake.rs"]
mod execution_events_intake;
#[path = "../facing_text_no_record_refs.rs"]
mod facing_text_no_record_refs;
#[path = "../forge_temporal_payload_tests.rs"]
mod forge_temporal_payload_tests;
#[path = "../fs_directory_path_refused.rs"]
mod fs_directory_path_refused;
#[path = "../fs_search_core_tests.rs"]
mod fs_search_core_tests;
#[path = "../git_bindings_tool_tests.rs"]
mod git_bindings_tool_tests;
#[path = "../git_clone_executor_tests.rs"]
mod git_clone_executor_tests;
#[path = "../git_repo_api_tests.rs"]
mod git_repo_api_tests;
#[path = "../git_repo_domain_tests.rs"]
mod git_repo_domain_tests;
#[path = "../git_repo_service_tests.rs"]
mod git_repo_service_tests;
#[path = "../goal_judge_prompt_tests.rs"]
mod goal_judge_prompt_tests;
#[path = "../harness_children_tests.rs"]
mod harness_children_tests;
#[path = "../human_input_event_tests.rs"]
mod human_input_event_tests;
#[path = "../input_schema_validation_tests.rs"]
mod input_schema_validation_tests;
#[path = "../isolation_modes.rs"]
mod isolation_modes;
#[path = "../judge_recursion_tests.rs"]
mod judge_recursion_tests;
#[path = "../judge_verdict_one_iteration_tests.rs"]
mod judge_verdict_one_iteration_tests;
#[path = "../judge_verdict_tests.rs"]
mod judge_verdict_tests;
#[path = "../llm_provider_headers_tests.rs"]
mod llm_provider_headers_tests;
#[path = "../llm_tool_cycle_tests.rs"]
mod llm_tool_cycle_tests;
#[path = "../local_image_ownership.rs"]
mod local_image_ownership;
#[path = "../matrix_steps_tests.rs"]
mod matrix_steps_tests;
#[path = "../mcp_connections_follow_ups.rs"]
mod mcp_connections_follow_ups;
#[path = "../model_step_start_event_tests.rs"]
mod model_step_start_event_tests;
#[path = "../model_step_tests.rs"]
mod model_step_tests;
#[path = "../network_decision_tests.rs"]
mod network_decision_tests;
#[path = "../network_layer_agents.rs"]
mod network_layer_agents;
#[path = "../network_layer_forwarder.rs"]
mod network_layer_forwarder;
#[path = "../network_layer_frontends.rs"]
mod network_layer_frontends;
#[path = "../network_layer_terminate.rs"]
mod network_layer_terminate;
#[path = "../network_mode_migration_tests.rs"]
mod network_mode_migration_tests;
#[path = "../network_policy_tests.rs"]
mod network_policy_tests;
#[path = "../network_wire_tests.rs"]
mod network_wire_tests;
#[path = "../nfs_gateway_integration_tests.rs"]
mod nfs_gateway_integration_tests;
#[path = "../output_handler_deferred_test.rs"]
mod output_handler_deferred_test;
#[path = "../own_mcp_binding_tests.rs"]
mod own_mcp_binding_tests;
#[path = "../persistent_volume_authorize_tests.rs"]
mod persistent_volume_authorize_tests;
#[path = "../produced_file_route_tests.rs"]
mod produced_file_route_tests;
#[path = "../published_image_record_tests.rs"]
mod published_image_record_tests;
#[path = "../remote_storage_refusal.rs"]
mod remote_storage_refusal;
#[path = "../runtime_registry_template_tests.rs"]
mod runtime_registry_template_tests;
#[path = "../schedule_owner_membership_tests.rs"]
mod schedule_owner_membership_tests;
#[path = "../schedule_tools_tests.rs"]
mod schedule_tools_tests;
#[path = "../script_api_tests.rs"]
mod script_api_tests;
#[path = "../script_domain_tests.rs"]
mod script_domain_tests;
#[path = "../script_service_tests.rs"]
mod script_service_tests;
#[path = "../security_seal_domain_tests.rs"]
mod security_seal_domain_tests;
#[path = "../stimulus_cluster_domain_tests.rs"]
mod stimulus_cluster_domain_tests;
#[path = "../system_state_refused_tests.rs"]
mod system_state_refused_tests;
#[path = "../temporal_integration_test.rs"]
mod temporal_integration_test;
#[path = "../temporal_mapper_tests.rs"]
mod temporal_mapper_tests;
#[path = "../temporal_worker_seal.rs"]
mod temporal_worker_seal;
#[path = "../tenant_scoped_validator_tests.rs"]
mod tenant_scoped_validator_tests;
#[path = "../tool_requirement_tests.rs"]
mod tool_requirement_tests;
#[path = "../trees_server_config_tests.rs"]
mod trees_server_config_tests;
#[path = "../validation_event_tests.rs"]
mod validation_event_tests;
#[path = "../vault_api.rs"]
mod vault_api;
#[path = "../vault_api_tool_use_and_listing.rs"]
mod vault_api_tool_use_and_listing;
#[path = "../vendored_seal_protocol.rs"]
mod vendored_seal_protocol;
#[path = "../vision_chat_message_tests.rs"]
mod vision_chat_message_tests;
#[path = "../volume_domain_tests.rs"]
mod volume_domain_tests;
#[path = "../volume_files_api_errors.rs"]
mod volume_files_api_errors;
#[path = "../volume_files_quota.rs"]
mod volume_files_quota;
#[path = "../volume_files_traversal.rs"]
mod volume_files_traversal;
#[path = "../volume_mounts_recorded.rs"]
mod volume_mounts_recorded;
#[path = "../webhook_source_authority_tests.rs"]
mod webhook_source_authority_tests;
#[path = "../webhook_source_note_tests.rs"]
mod webhook_source_note_tests;
#[path = "../workflow_approvals_tests.rs"]
mod workflow_approvals_tests;
#[path = "../workflow_attachments_tests.rs"]
mod workflow_attachments_tests;
#[path = "../workflow_domain_tests.rs"]
mod workflow_domain_tests;
#[path = "../workflow_handler_tenant_isolation.rs"]
mod workflow_handler_tenant_isolation;
#[path = "../workflow_repositories_tests.rs"]
mod workflow_repositories_tests;
#[path = "../workflow_signal_feedback_tests.rs"]
mod workflow_signal_feedback_tests;

use std::collections::BTreeSet;

const TESTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");

/// The files `Cargo.toml` keeps out of a plain `cargo test`.
fn left_out_by_the_manifest() -> BTreeSet<String> {
    include_str!("../../Cargo.toml")
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .filter(|line| line.contains("test = false"))
        .map(|line| {
            let name = line
                .split("name = \"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("`test = false` on a line with no name: {line}"));
            assert!(
                line.contains(&format!("path = \"tests/{name}.rs\"")),
                "{name} names another file: {line}"
            );
            name.to_string()
        })
        .collect()
}

/// The files this program holds: each `#[path = "../<file>.rs"]` above.
fn joined() -> BTreeSet<String> {
    include_str!("main.rs")
        .lines()
        .filter_map(|line| line.strip_prefix("#[path = \"../")?.strip_suffix(".rs\"]"))
        .map(str::to_string)
        .collect()
}

/// A file left out by the manifest and not joined here would run nowhere, and
/// nothing would say so; one joined and not left out would run twice.
#[test]
fn every_joined_file_runs_exactly_once() {
    let (left_out, joined) = (left_out_by_the_manifest(), joined());
    assert!(!joined.is_empty(), "no joined file was read from main.rs");
    let nowhere: Vec<_> = left_out.difference(&joined).collect();
    assert!(
        nowhere.is_empty(),
        "`test = false` in Cargo.toml and not in tests/together/main.rs, so never run: {nowhere:?}"
    );
    let twice: Vec<_> = joined.difference(&left_out).collect();
    assert!(
        twice.is_empty(),
        "in tests/together/main.rs without `test = false` in Cargo.toml, so run twice: {twice:?}"
    );
}

/// What a file may not do once it shares its process with the others.
#[test]
fn joined_files_share_no_process_state() {
    const REFUSED: [&str; 13] = [
        "#![",
        "set_var(",
        "remove_var(",
        "set_current_dir(",
        "set_hook(",
        "set_global_default(",
        "tracing_subscriber",
        "metrics_exporter",
        "test_db",
        "AEGIS_TEST_",
        "AEGIS_SEAWEED",
        "start_paused",
        "check_patterns_with(",
    ];
    let mut found = Vec::new();
    for name in joined() {
        let file = format!("{TESTS}/{name}.rs");
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{file}: {e}"));
        for (number, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for refused in REFUSED {
                if line.contains(refused) {
                    found.push(format!("{name}.rs:{}: {refused}", number + 1));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "such a file needs a program of its own, so take it out of main.rs and Cargo.toml:\n{}",
        found.join("\n")
    );
}
