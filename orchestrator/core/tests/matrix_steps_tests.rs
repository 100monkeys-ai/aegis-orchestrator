// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Matrix steps (AEGIS ADR-050, Update of 2026-12-19, E6, and second Update of
//! 2026-12-31, E17): one container step run once for each combination of
//! values, as registration reads it and as the worker is sent it.

use aegis_orchestrator_core::application::schema_registry::SchemaRegistry;
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowMapper;
use aegis_orchestrator_core::domain::step_room::{asked_by, Room};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{StateName, Workflow, WorkflowSpec};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_json::{json, Value};

const GIB: u64 = 1_073_741_824;

/// A workflow of the one state TEST, whose fields are the lines of `state`.
fn manifest(state: &str) -> String {
    let state: String = state.lines().map(|l| format!("      {l}\n")).collect();
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: versions
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
{state}      transitions: []
"#
    )
}

/// A step with this `matrix` and the lines of `more`, which may begin with a
/// name or an image of its own.
fn step(matrix: &str, more: &str) -> String {
    let own = |field: &str, line: &str| {
        if more.starts_with(field) {
            String::new()
        } else {
            format!("{line}\n")
        }
    };
    let name = own("name: ", "name: test");
    let image = own("image: ", "image: \"alpine:3.20\"");
    format!("kind: ContainerRun\n{name}{image}command: [\"run\"]\nmatrix: {matrix}\n{more}")
}

fn read(state: &str) -> Result<Workflow, String> {
    WorkflowParser::parse_yaml(&manifest(state)).map_err(|e| e.to_string())
}

fn registered(state: &str) -> Workflow {
    read(state).expect("the workflow registers")
}

/// The state TEST as the worker is sent it.
fn sent(workflow: &Workflow) -> Value {
    let definition =
        TemporalWorkflowMapper::to_temporal_definition(workflow, &TenantId::consumer())
            .expect("the workflow is mapped");
    serde_json::to_value(&definition).expect("it is JSON")["states"]["TEST"].clone()
}

fn step_names(state: &Value) -> Vec<String> {
    let steps = state["parallel_container_steps"].as_array();
    steps
        .expect("the state has steps")
        .iter()
        .map(|step| step["name"].as_str().expect("a name").to_string())
        .collect()
}

fn room_of(workflow: &Workflow) -> Room {
    let state = workflow.spec.states.values().next().expect("one state");
    asked_by(state).expect("a container state asks for room")
}

#[test]
fn the_cells_are_the_product_without_the_excluded_and_with_the_included() {
    let state = sent(&registered(&step(
        "{axes: {os: [Linux, \"Mac OS\"], node: [20, \"22.1\"]}, \
         exclude: [{os: \"Mac OS\", node: \"20\"}], \
         include: [{os: windows}, {os: windows, node: 18}]}",
        "",
    )));
    assert_eq!(
        step_names(&state),
        [
            "test-linux-20",
            "test-linux-22_1",
            "test-mac_os-22_1",
            "test-windows",
            "test-windows-18",
        ],
        "values are compared as text, and an included cell is named by the values it has"
    );
    assert_eq!(state["kind"], "ParallelContainerRun");
    assert_eq!(state["parallel_container_completion"], "all_succeed");
}

#[test]
fn the_axes_keep_the_order_they_are_written_in() {
    let state = sent(&registered(&step(
        "{axes: {z: [b, a], a: [true, 1.5]}}",
        "",
    )));
    assert_eq!(
        step_names(&state),
        ["test-b-true", "test-b-1_5", "test-a-true", "test-a-1_5"]
    );
}

#[test]
fn a_cells_values_are_filled_in_where_they_may_stand() {
    let workflow = registered(&step(
        "{axes: {node: [\"22.10\"]}}",
        r#"image: "node:{{matrix.node}}"
env: {NODE: "v{{{matrix.node}}}", RUN: "{{input.run}}/{{matrix.node}}"}
workdir: "/src/{{matrix.node}}"
cache: {key: "npm-{{matrix.node}}-{{input.lock}}", restore_keys: ["npm-{{matrix.node}}-"], paths: [/npm]}
artifacts: {name: "report-{{matrix.node}}", paths: [/report]}"#,
    ));
    let state = sent(&workflow);
    let cell = &state["parallel_container_steps"][0];
    assert_eq!(cell["name"], "test-22_10");
    assert_eq!(cell["image"], "node:22.10");
    assert_eq!(cell["env"]["NODE"], "v22.10");
    assert_eq!(
        cell["env"]["RUN"], "{{input.run}}/22.10",
        "any other template is the run's to fill in"
    );
    assert_eq!(cell["workdir"], "/src/22.10");
    assert_eq!(cell["cache"]["key"], "npm-22.10-{{input.lock}}");
    assert_eq!(cell["cache"]["restore_keys"], json!(["npm-22.10-"]));
    assert_eq!(cell["artifacts"]["name"], "report-22.10");
    assert!(state.get("cache").is_none(), "each cell has its own");
    assert!(state.get("artifacts").is_none(), "each cell has its own");

    let test = StateName::new("TEST").unwrap();
    let env = workflow.container_step_env(&test, "test-22_10");
    assert_eq!(env.expect("the cell has an env")["NODE"], "v22.10");
}

#[test]
fn a_value_is_filled_in_the_command_as_it_is_written() {
    let state = sent(&registered(
        r#"kind: ContainerRun
name: test
image: "alpine:3.20"
command: ["npm test", "{{matrix.flags}}"]
shell: true
matrix: {axes: {flags: ["--a && --b"]}}"#,
    ));
    let cell = &state["parallel_container_steps"][0];
    assert_eq!(cell["command"], json!(["npm test", "--a && --b"]));
    assert_eq!(cell["shell"], true);
}

#[test]
fn only_a_matrix_that_fails_fast_cancels_and_the_worker_is_told_how_many_run_at_once() {
    let told = |state: &str| {
        let state = sent(&registered(state));
        let field = |name: &str| state.get(name).cloned().unwrap_or(Value::Null);
        (
            field("parallel_container_cancel_on_failure"),
            field("parallel_container_max_parallel"),
        )
    };
    let steps = "kind: ParallelContainerRun\ncompletion: all_succeed\n\
                 steps: [{name: one, image: \"alpine:3.20\", command: [\"true\"]}]";
    assert_eq!(
        told(&step("{axes: {n: [1, 2, 3]}}", "")),
        (json!(true), Value::Null)
    );
    assert_eq!(
        told(&step(
            "{axes: {n: [1, 2, 3]}, fail_fast: false, max_parallel: 2}",
            ""
        )),
        (Value::Null, json!(2))
    );
    assert_eq!(
        told(&format!("{steps}\nmax_parallel: 1")),
        (Value::Null, json!(1))
    );
    assert_eq!(
        told(steps),
        (Value::Null, Value::Null),
        "what is sent for a workflow without either stays as it was"
    );
}

#[test]
fn a_state_asks_for_the_room_of_as_many_of_its_largest_steps_as_run_at_once() {
    let resources = "resources: {cpu: 1000, memory: 1Gi}";
    let all = registered(&step("{axes: {n: [1, 2, 3, 4, 5]}}", resources));
    let room = |cpus: u64, gib: u64| Room {
        cpu_millis: cpus * 1_000,
        memory_bytes: gib * GIB,
    };
    assert_eq!(room_of(&all), room(5, 5));
    let two = "{axes: {n: [1, 2, 3, 4, 5]}, max_parallel: 2}";
    assert_eq!(room_of(&registered(&step(two, resources))), room(2, 2));
    let written = registered(
        r#"kind: ParallelContainerRun
completion: all_succeed
max_parallel: 2
steps:
  - {name: one, image: "alpine:3.20", command: ["true"], resources: {cpu: 1000, memory: 1Gi}}
  - {name: cpu, image: "alpine:3.20", command: ["true"], resources: {cpu: 4000, memory: 1Gi}}
  - {name: memory, image: "alpine:3.20", command: ["true"], resources: {cpu: 1000, memory: 8Gi}}"#,
    );
    assert_eq!(
        room_of(&written),
        room(5, 9),
        "enough for any two of them, whichever run together"
    );
}

#[test]
fn a_matrix_that_cannot_be_run_as_written_is_refused() {
    let numbers = |count: u32| {
        let numbers: Vec<String> = (0..count).map(|n| n.to_string()).collect();
        numbers.join(", ")
    };
    let (sixteen, seventeen) = (numbers(16), numbers(17));
    let too_many = format!("{{axes: {{a: [{seventeen}], b: [{seventeen}]}}}}");
    let huge = format!(
        "{{axes: {{a: [{seventeen}], b: [{seventeen}], c: [{seventeen}], d: [{seventeen}]}}, exclude: [{{a: 0}}]}}"
    );
    for (matrix, why) in [
        ("{axes: {}}", "names no axis"),
        ("{axes: {n: []}}", "axis 'n' has no value"),
        ("{axes: {n: [1]}, exclude: [{n: 1}]}", "has no cell"),
        (too_many.as_str(), "more than 256"),
        (huge.as_str(), "more than 65536"),
        ("{axes: {node-version: [1]}}", "'node-version'"),
        ("{axes: {1st: [1]}}", "'1st'"),
        ("{axes: {n: [\"1.2\", \"1_2\"]}}", "'test-1_2'"),
        ("{axes: {n: [1]}, exclude: [{os: a}]}", "exclude names 'os'"),
        ("{axes: {n: [1]}, include: [{os: a}]}", "include names 'os'"),
        (
            "{axes: {n: [1]}, exclude: [{}]}",
            "entry of exclude is empty",
        ),
        (
            "{axes: {n: [1]}, include: [{}]}",
            "entry of include is empty",
        ),
        (
            "{axes: {n: [1], os: [a]}, include: [{os: a}]}",
            "would add nothing",
        ),
        ("{axes: {n: [\"{{input.x}}\"]}}", "holds {{ or }}"),
        ("{axes: {n: [1]}, max_parallel: 0}", "max_parallel"),
        ("{axes: {n: [1]}, retries: 2}", "a field it does not take"),
    ] {
        let refused = read(&step(matrix, "")).expect_err(matrix);
        assert!(refused.contains(why), "{matrix}: {refused}");
    }
    let most = format!("{{axes: {{a: [{sixteen}], b: [{sixteen}]}}}}");
    assert_eq!(step_names(&sent(&registered(&step(&most, "")))).len(), 256);
}

#[test]
fn a_step_that_a_matrix_cannot_fill_in_is_refused() {
    const ONLY: &str = "written {{matrix.<axis>}}";
    let axes = "{axes: {node: [20, 22]}}";
    for (more, why) in [
        ("retry: {max_attempts: 2}", "`retry`"),
        ("image_pull_policy: Always", "`image_pull_policy`"),
        (
            "output_handler: {type: agent, agent_id: reader}",
            "`output_handler`",
        ),
        ("image: \"node:{{matrix.nodes}}\"", "no axis 'nodes'"),
        ("env: {V: \"{{ matrix.node }}\"}", ONLY),
        ("env: {V: \"{{upper matrix.node}}\"}", ONLY),
        ("env: {V: \"{{lookup matrix 'node'}}\"}", ONLY),
        ("env: {V: \"{{@root.matrix.node}}\"}", ONLY),
        ("env: {V: \"{{#if matrix.node}}a{{/if}}\"}", ONLY),
        ("env: {V: \"{{#if input.a}}{{matrix.node}}{{/if}}\"}", ONLY),
        ("env: {V: \"{{matrix.node\"}", ONLY),
        ("name: test-{{matrix.node}}", "name"),
        (
            "volumes: [{name: src, mount_path: \"/src/{{matrix.node}}\"}]",
            "may stand only in",
        ),
        (
            "services: [{name: db, image: \"postgres:{{matrix.node}}\", ports: [5432]}]",
            "service",
        ),
        (
            "artifacts: {name: report, paths: [/report]}",
            "artifact name 'report'",
        ),
    ] {
        let refused = read(&step(axes, more)).expect_err(more);
        assert!(refused.contains(why), "{more}: {refused}");
    }
    let partial = step(
        "{axes: {node: [20], os: [linux]}, include: [{os: windows}]}",
        "image: \"node:{{matrix.node}}\"",
    );
    let refused = read(&partial).expect_err("a cell without a node");
    assert!(
        refused.contains("'test-windows'") && refused.contains("'node'"),
        "{refused}"
    );
    registered(&step(
        axes,
        "env: {V: \"{{BUILD.matrix}} {{eq input.kind 'matrix'}} {{#if input.a}}b{{/if}} {{matrix.node}}\"}",
    ));
}

#[test]
fn a_matrix_is_kept_as_it_was_written() {
    let written = registered(&step(
        "{axes: {z: [\"1.10\", 2], a: [x, true]}, exclude: [{z: 2, a: x}], \
         include: [{z: 3}], fail_fast: false, max_parallel: 2}",
        r#"env: {Z: "{{matrix.z}}"}
cache: {key: "k-{{matrix.z}}", paths: [/cache]}"#,
    ));
    // A JSONB column keeps no order of an object's keys, and `Value` sorts
    // them.
    let stored = serde_json::to_value(&written.spec).expect("it is stored as JSON");
    let stored: WorkflowSpec = serde_json::from_value(stored).expect("and read again");
    let mut from_store = written.clone();
    from_store.spec = stored;
    let cells = ["test-1_10-x", "test-1_10-true", "test-2-true", "test-3"];
    for workflow in [&written, &from_store] {
        assert_eq!(step_names(&sent(workflow)), cells);
        let yaml = WorkflowParser::to_yaml(workflow).expect("it is written as YAML");
        let manifest: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let state = &manifest["spec"]["states"]["TEST"];
        assert_eq!(state["kind"], "ContainerRun", "{yaml}");
        assert_eq!(state["name"], "test", "{yaml}");
        assert_eq!(state["env"]["Z"], "{{matrix.z}}", "{yaml}");
        assert_eq!(state["cache"]["key"], "k-{{matrix.z}}", "{yaml}");
        assert_eq!(state["matrix"]["axes"]["z"][0], "1.10", "{yaml}");
        let again = WorkflowParser::parse_yaml(&yaml).expect("it is read again");
        assert_eq!(sent(&again), sent(&written), "{yaml}");
    }
}

#[test]
fn the_published_schema_admits_a_matrix() {
    let registry = SchemaRegistry::build();
    let good = manifest(&step(
        "{axes: {node: [20, \"22.1\", true]}, include: [{node: 24}], max_parallel: 1}",
        "",
    ));
    let result = registry.validate("workflow", &good);
    assert!(result.valid, "{:?}", result.errors);
    let nested = manifest(&step("{axes: {node: [[20]]}}", ""));
    assert!(!registry.validate("workflow", &nested).valid);
}
