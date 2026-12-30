// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What of a workflow's services keeps its run off an edge host, said before
//! anything starts (ADR-117, Update of 2026-12-30 on services, item 6;
//! DEC-117 clause 15; zaru ITEM-907).

use aegis_orchestrator_core::application::edge::run_services::services_refusal;
use aegis_orchestrator_core::domain::edge::EdgeCapabilities;
use aegis_orchestrator_core::domain::workflow::Workflow;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

const PINNED: &str = "docker.io/library/postgres@sha256:\
                      bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A workflow whose one state has a service of `image`, with `more` of it.
fn workflow(image: &str, more: &str) -> Workflow {
    let manifest = format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
      kind: ContainerRun
      name: test
      image: "docker.io/library/busybox:1"
      command: ["true"]
      services:
        - name: postgres
          image: "{image}"
          ports: [5432]
{more}
      transitions: []
"#
    );
    WorkflowParser::parse_yaml(&manifest).expect("the manifest parses")
}

fn host(tools: &[&str]) -> EdgeCapabilities {
    EdgeCapabilities {
        local_tools: tools.iter().map(|tool| tool.to_string()).collect(),
        ..Default::default()
    }
}

#[test]
fn a_run_whose_services_the_host_may_not_run_is_refused_before_it_starts() {
    let ready = host(&["runner", "runner.services"]);
    assert_eq!(services_refusal(&workflow(PINNED, ""), &ready), None);

    let login = "          registry_credentials: \"secret:ci/registry\"";
    let secret = "          env: { PASSWORD: \"((secret.db/main#password))\" }";
    let older = host(&["runner"]);
    let unpushed = format!("localhost/aegis-run/app@sha256:{}", "b".repeat(64));
    for (workflow, host, why) in [
        (workflow(&unpushed, ""), &ready, "own store"),
        (
            workflow("docker.io/library/postgres:17", ""),
            &ready,
            "is not pinned",
        ),
        (workflow(PINNED, login), &ready, "registry"),
        (workflow(PINNED, secret), &ready, "secret"),
        (workflow(PINNED, ""), &older, "runs no services"),
    ] {
        let refused = services_refusal(&workflow, host).expect(why);
        assert!(refused.contains(why), "{refused}");
        assert!(refused.contains("nothing was started"), "{refused}");
    }
}

/// A run with no service asks nothing of its host for one.
#[test]
fn a_run_with_no_service_needs_no_host_that_runs_them() {
    let mut workflow = workflow(PINNED, "");
    for state in workflow.spec.states.values_mut() {
        state.services.clear();
    }
    assert_eq!(services_refusal(&workflow, &host(&["runner"])), None);
}
