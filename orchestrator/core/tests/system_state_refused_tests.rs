// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A workflow runs no shell command in the orchestrator (security-audits/019).
//!
//! The `System` state kind ran its command with `sh -c` inside the
//! orchestrator's own process and environment. A workflow runs a command in a
//! container instead (`kind: ContainerRun`). These tests hold that a manifest
//! naming `kind: System` is refused at the parse with a sentence pointing to
//! ContainerRun, and that no built-in workflow names it.

use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

const SYSTEM_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: shell-step
  version: "1.0.0"
spec:
  initial_state: RUN
  states:
    RUN:
      kind: System
      command: "env"
      transitions: []
"#;

/// A manifest with a System state is refused, and the refusal names
/// ContainerRun as the way to run a command.
#[test]
fn a_system_state_is_refused_at_the_parse() {
    let refused = WorkflowParser::parse_yaml(SYSTEM_STATE)
        .expect_err("a System state was accepted")
        .to_string();
    assert!(
        refused.contains("kind: System") && refused.contains("kind: ContainerRun"),
        "the refusal names System and ContainerRun: {refused}"
    );
}

/// No built-in workflow names a System state, and each still parses.
#[test]
fn no_builtin_workflow_has_a_system_state() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/templates/workflows");
    let mut seen = 0;
    for entry in std::fs::read_dir(dir).expect("the built-in workflows directory") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        seen += 1;
        let yaml = std::fs::read_to_string(&path).unwrap();
        let raw: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let states = raw["spec"]["states"]
            .as_mapping()
            .unwrap_or_else(|| panic!("{} has states", path.display()));
        for (name, state) in states {
            assert_ne!(
                state["kind"].as_str(),
                Some("System"),
                "{} state {:?} is a System state",
                path.display(),
                name
            );
        }
        WorkflowParser::parse_yaml(&yaml)
            .unwrap_or_else(|e| panic!("{} does not parse: {e}", path.display()));
    }
    assert!(seen > 0, "no built-in workflows were read");
}
