// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The example `aegis-system-agent-runtime` admits what the built-ins need.
//!
//! A tool call passes when the agent declares the tool and its security
//! context admits it; the context is node configuration, so the template an
//! operator copies it from must admit every tool of every built-in agent
//! bound to it. A context that lacks `aegis.workflow.create` leaves the
//! workflow generator unable to register what it generated
//! (aegis-architecture ITEM-5; DEC-52 clause 1, DEC-102 clause 1).

use aegis_orchestrator::commands::builtins::BUILTIN_AGENTS;
use aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser;

const CONTEXT: &str = "aegis-system-agent-runtime";
const TEMPLATE: &str = include_str!("../templates/config-with-examples.yaml");

/// The tool patterns of the template's commented example of `CONTEXT`.
fn example_patterns() -> Vec<String> {
    let name = format!("- name: \"{CONTEXT}\"");
    TEMPLATE
        .lines()
        .map(|line| line.trim_start().trim_start_matches('#').trim())
        .skip_while(|line| *line != name)
        .take_while(|line| !line.starts_with("deny_list:"))
        .filter_map(|line| line.strip_prefix("- tool_pattern: \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .collect()
}

fn admits(pattern: &str, tool: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => tool.starts_with(prefix),
        None => pattern == tool,
    }
}

#[test]
fn the_example_runtime_context_admits_every_tool_of_the_builtins_bound_to_it() {
    let patterns = example_patterns();
    assert!(
        !patterns.is_empty(),
        "the template has no {CONTEXT} example"
    );
    let mut bound = 0;
    let mut refused = Vec::new();
    for (name, yaml) in BUILTIN_AGENTS {
        let manifest = AgentManifestParser::parse_yaml(yaml)
            .unwrap_or_else(|e| panic!("built-in agent {name} parses: {e:#}"));
        if manifest.spec.security_context.as_deref() != Some(CONTEXT) {
            continue;
        }
        bound += 1;
        for tool in &manifest.spec.tools {
            if !patterns.iter().any(|pattern| admits(pattern, tool)) {
                refused.push(format!("{name} declares `{tool}`"));
            }
        }
    }
    assert!(bound > 0, "no built-in agent is bound to {CONTEXT}");
    assert!(
        refused.is_empty(),
        "the example {CONTEXT} refuses:\n{}",
        refused.join("\n")
    );
}

/// It is every task's context as well, so it holds no operator-only tool
/// and no wildcard over the workflow family (DEC-102 clause 1).
#[test]
fn the_example_runtime_context_admits_no_operator_only_tool() {
    for tool in [
        "aegis.workflow.delete",
        "aegis.workflow.remove",
        "aegis.task.remove",
        "aegis.system.info",
        "aegis.system.config",
    ] {
        assert!(
            !example_patterns()
                .iter()
                .any(|pattern| admits(pattern, tool)),
            "the example {CONTEXT} admits `{tool}`"
        );
    }
}
