// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D10: a stored workflow's `network_mode` moves forward to a
//! network policy, on fixture manifests.
//!
//! | Stored | Test |
//! |---|---|
//! | `egress`, one ssh host | `egress_becomes_any_public_host_on_443_and_ssh_on_22_to_the_bound_host` |
//! | `egress`, several ssh hosts | `egress_with_several_ssh_hosts_is_443_alone_and_reported` |
//! | `egress`, no ssh binding | `egress_with_no_ssh_binding_is_443_alone_and_reported` |
//! | `none`, a parallel step | `none_and_a_parallel_steps_mode_become_no_block` |
//! | another value | `another_value_is_left_and_reported` |
//! | the rewritten record reads | `a_rewritten_record_reads_as_a_workflow` |

use aegis_orchestrator_core::domain::network_policy::{EgressTarget, NetworkPolicy, Protocol};
use aegis_orchestrator_core::domain::workflow::{StateKind, StateName, Workflow};
use aegis_orchestrator_core::infrastructure::repositories::network_mode_migration::{
    rewrite_record, ssh_hosts,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_json::{json, Value};

/// A stored record: a workflow with one ContainerRun state, `network_mode`
/// put back on it as a record written before D10 has it.
fn stored(mode: Value) -> Value {
    let workflow = WorkflowParser::parse_yaml(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: d10-fixture
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: ContainerRun
      name: build
      image: "docker.io/library/rust:1.88"
      command: ["cargo", "build"]
      transitions: []
"#,
    )
    .expect("the fixture parses");
    let mut record = serde_json::to_value(&workflow).unwrap();
    put_mode(&mut record, &mode);
    record
}

fn put_mode(value: &mut Value, mode: &Value) {
    match value {
        Value::Object(object) => {
            if object.contains_key("image") {
                object.remove("network");
                object.insert("network_mode".into(), mode.clone());
            }
            for child in object.values_mut() {
                put_mode(child, mode);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| put_mode(i, mode)),
        _ => {}
    }
}

fn network_of(record: &Value) -> Option<NetworkPolicy> {
    let workflow: Workflow = serde_json::from_value(record.clone()).expect("the record reads");
    let state = workflow
        .spec
        .states
        .get(&StateName::new("BUILD").unwrap())
        .unwrap();
    match &state.kind {
        StateKind::ContainerRun { network, .. } => network.as_deref().cloned(),
        other => panic!("not a ContainerRun: {other:?}"),
    }
}

#[test]
fn egress_becomes_any_public_host_on_443_and_ssh_on_22_to_the_bound_host() {
    let hosts = ssh_hosts([
        "git@GitHub.com:100monkeys-ai/aegis.git",
        "https://gitlab.com/a/b.git",
        "git@github.com:other/repo.git",
    ]);
    assert_eq!(hosts, vec!["github.com"]);
    let mut record = stored(json!("egress"));
    let done = rewrite_record(&mut record, &hosts);
    assert!(done.changed && done.any_public_host);
    assert!(done.unmapped.is_empty(), "{:?}", done.unmapped);
    let policy = network_of(&record).expect("the step has a network");
    assert_eq!(policy.egress.len(), 2);
    assert_eq!(policy.egress[0].target, EgressTarget::AnyPublicHost);
    assert_eq!(policy.egress[0].ports, vec![443]);
    assert_eq!(policy.egress[1].ports, vec![22]);
    assert_eq!(policy.egress[1].protocol, Some(Protocol::Ssh));
    assert!(!record.to_string().contains("network_mode"));
}

#[test]
fn egress_with_several_ssh_hosts_is_443_alone_and_reported() {
    let hosts = ssh_hosts(["git@github.com:a/b.git", "git@codeberg.org:x/y"]);
    assert_eq!(hosts, vec!["codeberg.org", "github.com"]);
    let mut record = stored(json!("egress"));
    let done = rewrite_record(&mut record, &hosts);
    assert_eq!(network_of(&record).unwrap().egress.len(), 1);
    assert_eq!(done.unmapped.len(), 1);
    assert!(
        done.unmapped[0].contains("codeberg.org, github.com"),
        "{}",
        done.unmapped[0]
    );
}

#[test]
fn egress_with_no_ssh_binding_is_443_alone_and_reported() {
    let mut record = stored(json!("egress"));
    let done = rewrite_record(&mut record, &[]);
    assert!(done.any_public_host);
    assert_eq!(done.unmapped.len(), 1);
    assert!(done.unmapped[0].contains("port 22"), "{}", done.unmapped[0]);
    assert_eq!(network_of(&record).unwrap().egress.len(), 1);
}

#[test]
fn none_and_a_parallel_steps_mode_become_no_block() {
    for mode in [json!("none"), Value::Null] {
        let mut record = stored(mode);
        let done = rewrite_record(&mut record, &[]);
        assert!(done.changed && !done.any_public_host);
        assert_eq!(network_of(&record), None);
    }
    let mut parallel = json!({"steps": [{"name": "lint", "image": "x", "network_mode": "none"}]});
    rewrite_record(&mut parallel, &[]);
    assert_eq!(parallel, json!({"steps": [{"name": "lint", "image": "x"}]}));
}

#[test]
fn another_value_is_left_and_reported() {
    let mut record = stored(json!("host"));
    let done = rewrite_record(&mut record, &[]);
    assert!(!done.changed);
    assert_eq!(done.unmapped.len(), 1);
    assert!(
        done.unmapped[0].contains("\"host\""),
        "{}",
        done.unmapped[0]
    );
    assert!(record.to_string().contains("network_mode"));
}

#[test]
fn a_rewritten_record_reads_as_a_workflow() {
    let mut record = stored(json!("egress"));
    rewrite_record(&mut record, &["github.com".to_string()]);
    let workflow: Workflow = serde_json::from_value(record).unwrap();
    let yaml = WorkflowParser::to_yaml(&workflow).unwrap();
    WorkflowParser::parse_yaml(&yaml).expect("the rewritten workflow's YAML parses again");
}
