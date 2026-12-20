// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A step's network policy on the wire (AEGIS ADR-169 D10, Batch 2; its
//! Update of 2026-12-19, item 2).
//!
//! | Scenario | Test |
//! |---|---|
//! | Domain to wire and back | `a_policy_reads_back_from_its_wire_form_as_it_was` |
//! | The worker's JSON | `the_wire_json_names_the_requests_fields_and_enums` |
//! | A sender's rule a manifest could not declare | `a_wire_rule_a_manifest_could_not_declare_is_refused` |
//! | The Temporal definition | `a_container_states_definition_carries_its_effective_policy_in_wire_form` |

use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowMapper;
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::aegis_runtime_proto as wire;
use aegis_orchestrator_core::infrastructure::network_layer::wire::{
    policy_from_wire, policy_to_wire, policy_wire_json,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_json::json;

fn policy() -> NetworkPolicy {
    serde_yaml::from_str(
        "egress:\n  - preset: npm\n  - host: api.cloudflare.com\n    ports: [443]\n    protocol: tls\n  - any_public_host: true\n    ports: [443]\n",
    )
    .unwrap()
}

#[test]
fn a_policy_reads_back_from_its_wire_form_as_it_was() {
    let policy = policy();
    assert_eq!(policy_from_wire(Some(policy_to_wire(&policy))), Ok(policy));
    assert_eq!(policy_from_wire(None), Ok(NetworkPolicy::deny_all()));
}

#[test]
fn the_wire_json_names_the_requests_fields_and_enums() {
    assert_eq!(
        policy_wire_json(&policy()),
        json!({
            "egress": [
                {"preset": "npm", "ports": [], "protocol": "NETWORK_PROTOCOL_UNSPECIFIED", "tls": "TLS_MODE_PASSTHROUGH", "paths": []},
                {"host": "api.cloudflare.com", "ports": [443], "protocol": "NETWORK_PROTOCOL_TLS", "tls": "TLS_MODE_PASSTHROUGH", "paths": []},
                {"any_public_host": true, "ports": [443], "protocol": "NETWORK_PROTOCOL_UNSPECIFIED", "tls": "TLS_MODE_PASSTHROUGH", "paths": []}
            ],
            "peers": []
        })
    );
}

#[test]
fn a_wire_rule_a_manifest_could_not_declare_is_refused() {
    let refused = policy_from_wire(Some(wire::NetworkPolicy {
        egress: vec![wire::EgressRule {
            target: Some(wire::egress_rule::Target::Host("example.org".into())),
            ports: vec![],
            protocol: wire::NetworkProtocol::Tls as i32,
            tls: 0,
            paths: vec![],
            inject: None,
        }],
        peers: vec![],
    }));
    assert!(refused.is_err(), "a host rule with no port was accepted");
}

#[test]
fn a_container_states_definition_carries_its_effective_policy_in_wire_form() {
    let workflow = WorkflowParser::parse_yaml(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: wire-fixture
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: ContainerRun
      name: build
      image: "docker.io/library/node:24"
      command: ["npm", "ci"]
      network:
        egress:
          - preset: npm
      transitions: []
"#,
    )
    .unwrap();
    let definition =
        TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer()).unwrap();
    let state = serde_json::to_value(&definition.states["BUILD"]).unwrap();
    assert_eq!(
        state["container_run_network"]["egress"][0]["preset"],
        json!("npm")
    );
    assert!(state.get("container_run_network_mode").is_none());
}
