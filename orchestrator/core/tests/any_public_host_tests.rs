// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169, Update of 2026-12-24: a workflow that opens its network to
//! any host, as registration reads it.
//!
//! | Item | Test |
//! |---|---|
//! | 1 and 4, in every place a workflow declares a network | `every_network_a_workflow_declares_is_held_to_what_a_manifest_may_open` |
//! | 1 and 4, an agent | `an_agents_network_is_held_to_the_same` |
//! | 5, the node's setting | `a_node_names_its_own_addresses`, `a_node_that_names_none_still_starts` |
//! | 7 | `a_step_given_a_secret_and_any_host_registers_once_its_warning_is_acknowledged`, `only_a_step_that_has_both_is_warned_of`, `the_warning_names_each_variable_that_holds_a_secret`, `each_variable_of_an_open_step_that_holds_a_secret_is_named`, `a_template_beside_a_secret_of_an_open_step_is_refused` |

use aegis_orchestrator_core::domain::agent::AgentManifest;
use aegis_orchestrator_core::domain::node_config::{NetworkLayerConfig, NodeConfigManifest};
use aegis_orchestrator_core::domain::workflow::{
    check_registration_consent, RegistrationConsent, RegistrationRefusal, Workflow,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

const ANY: &str = "{egress: [{host: \"*\", ports: [443]}]}";
const NAMED: &str = "{egress: [{host: api.example.com, ports: [443], protocol: tls}]}";
const SECRET: &str = "{API_KEY: \"((secret.search#key))\"}";

/// A workflow of a container state FETCH, with a service `cache`, and a
/// parallel state BOTH of one step `read`; each of `networks` is the
/// workflow's, FETCH's, the service's and the step's, `null` for none.
fn manifest(networks: [&str; 4], envs: [&str; 3]) -> String {
    let [workflow, fetch, cache, read] = networks;
    let [fetch_env, cache_env, read_env] = envs;
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: research
  version: "1.0.0"
spec:
  initial_state: FETCH
  network: {workflow}
  states:
    FETCH:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      env: {fetch_env}
      network: {fetch}
      services:
        - name: cache
          image: "docker.io/library/redis:7"
          ports: [6379]
          env: {cache_env}
          network: {cache}
      transitions:
        - condition: always
          target: BOTH
    BOTH:
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - name: read
          image: "docker.io/library/alpine:3.20"
          command: ["true"]
          env: {read_env}
          network: {read}
      transitions: []
"#
    )
}

fn workflow(networks: [&str; 4], envs: [&str; 3]) -> Workflow {
    WorkflowParser::parse_yaml(&manifest(networks, envs)).expect("the workflow parses")
}

fn warned(workflow: &Workflow, acknowledged: &[&str]) -> Vec<(String, String)> {
    match check_registration_consent(
        workflow,
        &RegistrationConsent {
            authority: false,
            acknowledged_warnings: acknowledged.iter().map(|a| a.to_string()).collect(),
        },
    ) {
        Ok(()) => Vec::new(),
        Err(RegistrationRefusal::Unacknowledged(warnings)) => {
            warnings.into_iter().map(|w| (w.tool, w.sentence)).collect()
        }
        Err(other) => panic!("{other:?}"),
    }
}

#[test]
fn every_network_a_workflow_declares_is_held_to_what_a_manifest_may_open() {
    const NO_ENV: [&str; 3] = ["{}", "{}", "{}"];
    let refused = [
        (
            "{egress: [{host: \"*.com\", ports: [443], protocol: tls}]}",
            "at least two labels after the star",
        ),
        ("{egress: [{host: \"*\", ports: [22]}]}", "443 and 80"),
    ];
    for (network, sentence) in refused {
        for (place, owner) in ["spec.network", "FETCH", "cache", "read"]
            .into_iter()
            .enumerate()
        {
            let mut networks = ["null"; 4];
            networks[place] = network;
            let e = WorkflowParser::parse_yaml(&manifest(networks, NO_ENV))
                .expect_err(owner)
                .to_string();
            assert!(e.contains(sentence), "{owner}: {e}");
            assert!(e.contains(owner), "{owner}: {e}");
        }
    }
    workflow([ANY, "null", ANY, NAMED], NO_ENV);
}

#[test]
fn an_agents_network_is_held_to_the_same() {
    let agent = |network: &str| -> Result<(), String> {
        serde_yaml::from_str::<AgentManifest>(&format!(
            r#"apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: reader
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: "Read the page."
  security:
    network: {network}
"#
        ))
        .expect("the agent reads")
        .validate()
    };
    let e = agent("{egress: [{host: \"*.com\", ports: [443], protocol: tls}]}").unwrap_err();
    assert!(e.contains("at least two labels after the star"), "{e}");
    let e = agent("{egress: [{host: \"*\", ports: [22]}]}").unwrap_err();
    assert!(e.contains("443 and 80"), "{e}");
    agent(ANY).expect("any public host on 443");
}

#[test]
fn a_node_names_its_own_addresses() {
    let read = |own: &str| {
        serde_yaml::from_str::<NetworkLayerConfig>(&format!(
            "subnet_pool: 10.128.0.0/16\nattach: {{container: {{container: core}}}}\n{own}"
        ))
    };
    let config = read("own_addresses: [\"93.184.215.20\", \"2606:4700::20\"]\n").unwrap();
    assert_eq!(config.own_addresses.len(), 2);
    assert!(read("").unwrap().own_addresses.is_empty());
    assert!(read("own_addresses: [\"core.example.org\"]\n").is_err());
}

#[test]
fn a_node_that_names_none_still_starts() {
    // Where a step is placed, the open context is refused (steps.rs).
    let node = |allow: bool, own: &str| {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.network_layer = Some(
            serde_yaml::from_str(&format!(
                "subnet_pool: 10.128.0.0/16\nattach: {{container: {{container: core}}}}\nown_addresses: {own}\n"
            ))
            .unwrap(),
        );
        manifest.spec.security_contexts = Some(
            serde_yaml::from_str(&format!(
                "- name: open-plan\n  network:\n    max_egress: any\n    allow_any_public_host: {allow}\n"
            ))
            .unwrap(),
        );
        manifest.validate()
    };
    node(true, "[]").expect("the node starts");
    node(true, "[\"192.0.2.1\"]").expect("the addresses are named");
    node(false, "[]").expect("no context is opened");
}

/// aegis-architecture ITEM-584: a workflow that has an agent writes each
/// reference out in full, whatever its step may reach.
#[test]
fn a_workflow_with_an_agent_writes_its_references_out_in_full() {
    let parse = |network: &str, beside: &str, last: &str, reference: &str| {
        WorkflowParser::parse_yaml(
            &r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: beside-an-agent
  version: "1.0.0"
spec:
  initial_state: FETCH
  states:
    FETCH:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      env: {TOKEN: "REFERENCE"}
      network: NETWORK
      BESIDE
      transitions:
        - condition: always
          target: LAST
    LAST: AFTER
"#
            .replace("REFERENCE", reference)
            .replace("NETWORK", network)
            .replace("BESIDE", beside)
            .replace("AFTER", last),
        )
        .map_err(|e| e.to_string())
    };
    let plain = "shell: false";
    let handler = "output_handler: {type: agent, agent_id: formatter}";
    let note = "{kind: Action, action: update_blackboard, args: {note: done}, transitions: []}";
    let agent = "{kind: Agent, agent: reviewer, input: \"review it\", transitions: []}";
    let agents = "{kind: ParallelAgents, agents: [{agent: reviewer, input: \"review it\"}], consensus: {strategy: weighted_average}, transitions: []}";
    let child = "{kind: Subworkflow, workflow_id: child-workflow, mode: blocking, result_key: child_output, transitions: []}";
    let judged =
        "{kind: Action, action: workflow_create, args: {request: \"{}\"}, transitions: []}";
    for (beside, last, has_an_agent) in [
        (plain, note, false),
        (handler, note, true),
        (plain, agent, true),
        (plain, agents, true),
        (plain, child, true),
        (plain, judged, true),
    ] {
        for network in [NAMED, ANY] {
            parse(network, beside, last, "((secret.a#k))").expect(last);
            let picked = parse(network, beside, last, "((secret.{{{input.name}}}))");
            assert_eq!(picked.is_err(), has_an_agent, "{beside} {last} {network}");
            if let Err(e) = picked {
                assert!(e.contains("written out in full"), "{e}");
                assert!(e.contains("TOKEN"), "{e}");
            }
        }
    }
}

/// aegis-architecture ITEM-584: a variable whose secret the input picks holds
/// no other template, whatever its step may reach; its step would be refused
/// at every run.
#[test]
fn a_template_beside_a_secret_the_input_picks_is_refused() {
    let parse = |value: &str| {
        WorkflowParser::parse_yaml(&manifest(
            ["null", NAMED, "null", NAMED],
            [&format!("{{TOKEN: \"{value}\"}}"), "{}", "{}"],
        ))
        .map_err(|e| e.to_string())
    };
    for value in [
        "https://{{input.host}}/((secret.{{{input.name}}}))",
        "((secret.{{{input.name}}})){{{input.x}}}",
        "{{#if input.c}}((secret.{{{input.name}}})){{/if}}",
    ] {
        let e = parse(value).expect_err(value);
        assert!(e.contains("FETCH"), "{value}: {e}");
        assert!(e.contains("TOKEN"), "{value}: {e}");
        assert!(e.contains("variable of its own"), "{value}: {e}");
    }
    for value in [
        "Bearer ((secret.{{{input.name}}}))",
        "((secret.{{{input.name}}})):((secret.a#k))",
        "https://{{input.host}}/((secret.a#k))",
    ] {
        parse(value).expect(value);
    }
}

#[test]
fn each_variable_of_an_open_step_that_holds_a_secret_is_named() {
    let wf = workflow(
        [ANY, "null", ANY, NAMED],
        [
            "{TOKEN: \"((secret.search#key))\", QUERY: \"{{{input.query}}}\", ID: \"((secret.search#id))\"}",
            SECRET,
            SECRET,
        ],
    );
    assert_eq!(
        wf.open_secret_variables(),
        ["FETCH/ID", "FETCH/TOKEN", "FETCH.cache/API_KEY"]
    );
}

#[test]
fn a_template_beside_a_secret_of_an_open_step_is_refused() {
    let parse = |network: &str, value: &str| {
        WorkflowParser::parse_yaml(&manifest(
            ["null", network, "null", NAMED],
            [&format!("{{TOKEN: \"{value}\"}}"), "{}", "{}"],
        ))
        .map_err(|e| e.to_string())
    };
    for value in [
        "((secret.a#k)){{{input.x}}}",
        "{{input.x}} ((secret.a#k))",
        "{{#if input.c}}((secret.a#k)){{/if}}{{{input.x}}}",
        "((secret.a#k)){{{input.x}}}{{{input.y}}}",
        "((secret.{{#if input.c}}a{{/if}}#k))",
        "((secret.{{lookup input.names input.n}}#k))",
        "((secret.{{name}}#k))",
        "((secret.{{! a note }}a#k))",
        "((secret.{{{{input.x}}}}#k))",
        "((secret.{{{input.x}}#k))",
        "((secret.{{{input.x}}}",
        "((secret.{{{REVIEW.output}}}))",
    ] {
        let e = parse(ANY, value).expect_err(value);
        assert!(e.contains("FETCH"), "{value}: {e}");
        assert!(e.contains("TOKEN"), "{value}: {e}");
        assert!(e.contains("variable of its own"), "{value}: {e}");
        // A step that names its hosts takes any template beside a reference,
        // and inside one only a plain value of the run's input.
        assert_eq!(
            parse(NAMED, value).is_ok(),
            value.contains("((secret.a#k))"),
            "{value}"
        );
    }
    for (value, references) in [
        ("((secret.a#k))", 1),
        ("Bearer ((secret.a#k))", 1),
        ("((secret.a#id)):((secret.a#k))", 2),
        ("((secret.{{{input.name}}}))", 1),
        ("((secret.{{ input.team }}/a#{{input.field}}))", 1),
    ] {
        let wf = parse(ANY, value).expect(value);
        assert_eq!(
            wf.open_secret_variables(),
            vec!["FETCH/TOKEN"; references],
            "one entry for each reference of {value}"
        );
    }
}

#[test]
fn a_step_given_a_secret_and_any_host_registers_once_its_warning_is_acknowledged() {
    // FETCH inherits the workflow's network; the service and the step declare
    // their own.
    let wf = workflow([ANY, "null", ANY, ANY], [SECRET, SECRET, SECRET]);
    let warnings = warned(&wf, &[]);
    let steps = ["BOTH.read", "FETCH", "FETCH.cache"];
    assert_eq!(
        warnings.iter().map(|w| w.0.as_str()).collect::<Vec<_>>(),
        ["network:BOTH.read", "network:FETCH", "network:FETCH.cache"]
    );
    for ((_, sentence), step) in warnings.iter().zip(steps) {
        for words in [step, "research 1.0.0", "secret", "any host"] {
            assert!(sentence.contains(words), "{words}: {sentence}");
        }
    }
    let left = warned(&wf, &["network:FETCH", "network:FETCH.cache"]);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].0, "network:BOTH.read");
    // The author's acknowledgement is enough: it is no unattended call, which
    // needs the workspace's authority.
    assert!(warned(
        &wf,
        &["network:BOTH.read", "network:FETCH", "network:FETCH.cache"]
    )
    .is_empty());
}

#[test]
fn the_warning_names_each_variable_that_holds_a_secret() {
    let chosen = "the run's input chooses which secret";
    let wf = workflow(
        ["null", ANY, "null", NAMED],
        [
            "{TOKEN: \"((secret.search#key))\", QUERY: \"{{{input.query}}}\", PICKED: \"((secret.{{{input.name}}}))\"}",
            "{}",
            "{}",
        ],
    );
    let warnings = warned(&wf, &[]);
    assert_eq!(warnings.len(), 1);
    let (acknowledges, sentence) = &warnings[0];
    assert_eq!(acknowledges, "network:FETCH");
    assert!(
        sentence.contains(&format!("PICKED ({chosen}), TOKEN ")),
        "{sentence}"
    );
    assert!(!sentence.contains("QUERY"), "{sentence}");
    // A fixed reference gets no such words.
    let fixed = workflow(["null", ANY, "null", NAMED], [SECRET, "{}", "{}"]);
    let sentence = &warned(&fixed, &[])[0].1;
    assert!(sentence.contains("API_KEY"), "{sentence}");
    assert!(!sentence.contains(chosen), "{sentence}");
}

#[test]
fn only_a_step_that_has_both_is_warned_of() {
    // One step fetches from any host with no secret, the other holds the
    // secret and names its host.
    let split = workflow(["null", ANY, "null", NAMED], ["{}", "{}", SECRET]);
    assert!(warned(&split, &[]).is_empty());
    // A step's own network replaces the workflow's, and a service that
    // declares none has none.
    let narrowed = workflow([ANY, NAMED, "null", NAMED], [SECRET, SECRET, SECRET]);
    assert!(warned(&narrowed, &[]).is_empty());
    let plain = workflow(
        [ANY, "null", ANY, ANY],
        ["{QUERY: \"{{input.query}}\"}", "{}", "{}"],
    );
    assert!(warned(&plain, &[]).is_empty());
}
