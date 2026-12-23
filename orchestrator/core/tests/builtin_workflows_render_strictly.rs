// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Every built-in workflow renders in strict mode with only its required
//! inputs (AEGIS DEC-31 c3, CLAUSE-474; zaru ITEM-1541).
//!
//! The worker renders a workflow's templates strictly: a bare expression
//! whose key is missing answers `{{ ERROR: <error> }}` instead of nothing. A
//! built-in may read an optional input, a state the run did not enter or a
//! field an answer may leave out only as a helper's parameter
//! (`{{#if x}}`, `{{default x ""}}`).
//!
//! Each manifest of `cli/templates/workflows` is walked along its
//! transitions from its initial state. Every state is entered with every
//! blackboard its routes leave, and each of its templates is rendered with
//! it. A state's result is the least the worker stores for its kind
//! (`aegis-temporal-worker` `src/workflows/aegis-workflow.ts`), so a field
//! that only some answers carry is missing here.

use aegis_orchestrator_core::infrastructure::prompt_template_engine::render_error_placeholder;
use handlebars::{Context, Handlebars, Helper, HelperResult, JsonRender, Output, RenderContext};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};

const ERROR: &str = "{{ ERROR";

/// A helper's parameter, null when its path is missing.
fn param(h: &Helper<'_>, index: usize) -> Value {
    h.param(index)
        .map(|p| p.value().clone())
        .unwrap_or(Value::Null)
}

fn default_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let value = param(h, 0);
    let chosen = if value.is_null() || value == "" {
        param(h, 1)
    } else {
        value
    };
    out.write(&chosen.render())?;
    Ok(())
}

fn json_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    out.write(&param(h, 0).to_string())?;
    Ok(())
}

fn first_line_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let text = param(h, 0).render();
    out.write(text.lines().next().unwrap_or_default().trim())?;
    Ok(())
}

fn trim_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    out.write(param(h, 0).render().trim())?;
    Ok(())
}

fn keys_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let keys: Vec<String> = param(h, 0)
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    out.write(&json!(keys).to_string())?;
    Ok(())
}

/// The worker's engine: strict, with the worker's helpers the built-ins use.
/// A helper it does not register fails its template.
fn engine() -> Handlebars<'static> {
    let mut engine = Handlebars::new();
    engine.set_strict_mode(true);
    engine.register_helper("default", Box::new(default_helper));
    engine.register_helper("json", Box::new(json_helper));
    engine.register_helper("first_line", Box::new(first_line_helper));
    engine.register_helper("trim", Box::new(trim_helper));
    engine.register_helper("keys", Box::new(keys_helper));
    engine
}

/// The template rendered against the blackboard, which it also reads under
/// `blackboard`, or the placeholder of its error.
fn render(engine: &Handlebars<'_>, template: &str, blackboard: &Map<String, Value>) -> String {
    let mut context = blackboard.clone();
    context.insert("blackboard".to_string(), Value::Object(blackboard.clone()));
    engine
        .render_template(template, &Value::Object(context))
        .unwrap_or_else(|e| render_error_placeholder(template, &e))
}

/// A value of the type an input's schema names.
fn sample(schema: &Value) -> Value {
    match schema["type"].as_str() {
        Some("boolean") => json!(true),
        Some("integer") | Some("number") => json!(1),
        Some("array") => json!([]),
        Some("object") => json!({}),
        _ => json!("sample"),
    }
}

/// The workflow's required inputs and no other.
fn required_input(workflow: &Value) -> Map<String, Value> {
    let schema = &workflow["metadata"]["input_schema"];
    schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|key| (key.to_string(), sample(&schema["properties"][key])))
        .collect()
}

/// The blackboard a run starts with.
fn first_blackboard(workflow: &Value) -> Map<String, Value> {
    let context = workflow["spec"]["context"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut blackboard = context.clone();
    blackboard.insert("tenant_id".to_string(), json!("tenant"));
    blackboard.insert("intent".to_string(), json!(""));
    blackboard.insert("input".to_string(), json!(required_input(workflow)));
    blackboard.insert("attachments".to_string(), json!([]));
    blackboard.insert(
        "workflow".to_string(),
        json!({
            "name": workflow["metadata"]["name"],
            "version": workflow["metadata"]["version"],
            "context": context,
            "storage": {},
        }),
    );
    if !workflow["spec"]["repositories"].is_null() {
        blackboard.insert(
            "repository".to_string(),
            json!({
                "label": "repo",
                "path": "/workspace/repo",
                "branch": "work",
                "ref": "main",
                "started_from": "0000000",
                "tests": null,
            }),
        );
    }
    blackboard
}

/// What a state's result says of its step.
#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Done,
    Failed,
}

/// The least the worker stores for a state of this kind and outcome.
fn state_result(state: &Value, outcome: Outcome) -> Value {
    let done = outcome == Outcome::Done;
    match state["kind"].as_str().unwrap_or_default() {
        "Agent" if done => json!({ "status": "completed", "output": "an answer" }),
        "Agent" => json!({ "status": "failed", "error": "the agent failed" }),
        "ParallelAgents" => json!({
            "status": "completed",
            "consensus": { "score": 0.9, "confidence": 0.9 },
        }),
        "Human" => json!({ "response": "an answer", "timeout": false }),
        "ContainerRun" => {
            let exit_code = if done { 0 } else { 1 };
            let step = json!({
                "exit_code": exit_code,
                "stdout": "out",
                "stderr": "err",
                "duration_ms": 1,
                "attempts": 1,
            });
            let mut result = step.clone();
            result["status"] = json!(if done { "success" } else { "failed" });
            result["output"] = step;
            result
        }
        "Action" => action_result(state["action"].as_str().unwrap_or_default(), done),
        kind => panic!("this test does not know what a {kind} state stores"),
    }
}

/// An `Action` state's result: a repository or tree action answers its four
/// fields, a host action its `result`; either adds `sentence` when it failed.
fn action_result(action: &str, done: bool) -> Value {
    let mut output = match action {
        "update_blackboard" => return json!({ "status": "success", "exit_code": 0 }),
        "repository_diff"
        | "repository_commit"
        | "repository_land"
        | "tree_diff"
        | "tree_write"
        | "drift_report"
        | "tree_land"
        | "tree_cut"
        | "archive_render"
        | "archive_push"
        | "archive_deploy_wait" => {
            json!({ "commit_sha": "c", "branch": "b", "ref": "r", "diff": "d" })
        }
        "host_state_plan" | "host_state_apply" if done => {
            json!({ "result": { "changed_hosts": 0, "failed_hosts": 0 } })
        }
        "provider_state_plan" | "provider_state_apply" if done => {
            json!({ "result": { "changed": 0, "failed": 0 } })
        }
        "agent_create" if done => {
            json!({ "result": { "deployed": true, "name": "a", "version": "1.0.0" } })
        }
        // A create that raised the person's consent card names no workflow.
        "workflow_create" if done => json!({ "result": { "status": "approval_pending" } }),
        "tool_call" if done => json!({ "result": {} }),
        "host_state_plan"
        | "host_state_apply"
        | "provider_state_plan"
        | "provider_state_apply"
        | "agent_create"
        | "workflow_create"
        | "tool_call" => {
            json!({ "result": null })
        }
        _ => panic!("this test does not know what the action {action} answers"),
    };
    if done {
        return json!({ "status": "success", "exit_code": 0, "output": output });
    }
    output["sentence"] = json!("refused");
    json!({ "status": "failed", "exit_code": 1, "error": "refused", "output": output })
}

/// The outcomes of a step that can take a transition.
fn outcomes(state: &Value, transition: &Value) -> Vec<Outcome> {
    let may_fail = state["kind"] == "Action" && state["action"] != "update_blackboard";
    match transition["condition"].as_str().unwrap_or_default() {
        "on_failure" | "exit_code_non_zero" | "exit_code" => vec![Outcome::Failed],
        "always" | "custom" if may_fail => vec![Outcome::Done, Outcome::Failed],
        _ => vec![Outcome::Done],
    }
}

/// Every string under `value`, with the path it is read at.
fn strings(path: &str, value: &Value, found: &mut Vec<(String, String)>) {
    match value {
        Value::String(text) => found.push((path.to_string(), text.clone())),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                strings(&format!("{path}[{index}]"), item, found);
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields {
                strings(&format!("{path}.{key}"), field, found);
            }
        }
        _ => {}
    }
}

/// The fields of a state the worker renders on entering it.
const RENDERED: &[&str] = &[
    "agent", "agents", "args", "command", "env", "image", "input", "intent", "name", "prompt",
    "workdir",
];

struct Walk<'a> {
    engine: Handlebars<'static>,
    workflow: &'a Value,
    seen: HashSet<(String, String)>,
    entered: BTreeSet<String>,
    failures: BTreeSet<String>,
}

impl Walk<'_> {
    fn check(&mut self, at: &str, template: &str, blackboard: &Map<String, Value>) -> String {
        let text = render(&self.engine, template, blackboard);
        if text.contains(ERROR) {
            self.failures
                .insert(format!("{at}: {template}\n    {text}"));
        }
        text
    }

    /// The run's answer, rendered when the run completes.
    fn end(&mut self, blackboard: &Map<String, Value>) {
        let mut templates = Vec::new();
        strings(
            "output_template",
            &self.workflow["metadata"]["output_template"],
            &mut templates,
        );
        for (at, template) in templates {
            self.check(&at, &template, blackboard);
        }
    }

    fn enter(&mut self, name: &str, mut blackboard: Map<String, Value>) {
        let key = (
            name.to_string(),
            Value::Object(blackboard.clone()).to_string(),
        );
        if !self.seen.insert(key) {
            return;
        }
        self.entered.insert(name.to_string());
        let workflow = self.workflow;
        let state = &workflow["spec"]["states"][name];
        assert!(state.is_object(), "a transition names no state: {name}");

        let mut templates = Vec::new();
        for field in RENDERED {
            strings(&format!("{name}.{field}"), &state[*field], &mut templates);
        }
        let rendered: Vec<(String, String)> = templates
            .into_iter()
            .map(|(at, template)| {
                let text = self.check(&at, &template, &blackboard);
                (at, text)
            })
            .collect();
        // `update_blackboard` writes its arguments once all are rendered.
        if state["action"] == "update_blackboard" {
            for (at, text) in rendered {
                let key = at.rsplit('.').next().unwrap_or_default();
                blackboard.insert(key.to_string(), json!(text));
            }
        }
        if let Some(template) = state["output_handler"]["input_template"].as_str() {
            let context = Map::from_iter([
                ("output".to_string(), json!("out")),
                ("intent".to_string(), json!("")),
            ]);
            self.check(&format!("{name}.output_handler"), template, &context);
        }

        let leave = |outcome: Outcome| {
            let mut left = blackboard.clone();
            left.insert(name.to_string(), state_result(state, outcome));
            if state["kind"] == "Human" {
                left.insert(
                    "human".to_string(),
                    json!({ "response": "an answer", "feedback": "" }),
                );
            }
            left
        };

        let transitions = state["transitions"].as_array().cloned().unwrap_or_default();
        // A step that is done and matches no transition ends the run.
        let goes_on = transitions.iter().any(|t| {
            !matches!(
                t["condition"].as_str(),
                Some("on_failure" | "exit_code_non_zero" | "exit_code")
            )
        });
        if !goes_on && state["outcome"] != "failed" {
            self.end(&leave(Outcome::Done));
        }
        for transition in &transitions {
            let target = transition["target"].as_str().unwrap_or_default();
            for outcome in outcomes(state, transition) {
                let mut left = leave(outcome);
                if let Some(feedback) = transition["feedback"].as_str() {
                    let text = self.check(&format!("{name} -> {target} feedback"), feedback, &left);
                    let mut human = left
                        .get("human")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    human.insert("feedback".to_string(), json!(text));
                    left.insert("human".to_string(), Value::Object(human));
                }
                self.enter(target, left);
            }
        }
    }
}

/// The templates of `workflow` that render the error placeholder on some
/// route, and the states no route enters.
fn failures(workflow: &Value) -> Vec<String> {
    let mut walk = Walk {
        engine: engine(),
        workflow,
        seen: HashSet::new(),
        entered: BTreeSet::new(),
        failures: BTreeSet::new(),
    };
    let initial = workflow["spec"]["initial_state"]
        .as_str()
        .expect("a workflow names its initial state");
    walk.enter(initial, first_blackboard(workflow));
    let states = workflow["spec"]["states"]
        .as_object()
        .expect("a workflow has states");
    let mut found: Vec<String> = walk.failures.into_iter().collect();
    found.extend(
        states
            .keys()
            .filter(|name| !walk.entered.contains(*name))
            .map(|name| format!("{name}: no route enters it, so it was not rendered")),
    );
    found
}

fn manifest(yaml: &str) -> Value {
    serde_yaml::from_str(yaml).expect("the manifest reads as JSON")
}

#[test]
fn every_built_in_workflow_renders_with_only_its_required_inputs() {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cli/templates/workflows");
    let mut read = 0;
    let mut wrong = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the built-in workflows directory reads") {
        let path = entry.expect("a directory entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let yaml = std::fs::read_to_string(&path).expect("the built-in reads");
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        for failure in failures(&manifest(&yaml)) {
            wrong.push(format!("{file} {failure}"));
        }
        read += 1;
    }
    assert!(read >= 12, "the built-ins were found: {read}");
    wrong.sort();
    assert!(
        wrong.is_empty(),
        "these templates render the strict error placeholder:\n{}",
        wrong.join("\n")
    );
}

/// Guard: the walk finds a bare optional input and a bare read of a state
/// the run did not enter, and takes the guarded form of each.
#[test]
fn the_walk_finds_a_bare_missing_key_and_takes_a_guarded_one() {
    let with = |cut: &str, sha: &str| {
        manifest(&format!(
            r#"
metadata:
  name: guard
  input_schema:
    type: object
    properties:
      task: {{ type: string }}
      cut: {{ type: string }}
    required: [task]
spec:
  initial_state: WRITE
  states:
    WRITE:
      kind: Action
      action: tree_write
      args:
        message: "{{{{input.task}}}}"
      transitions:
        - condition: on_success
          target: CUT
        - condition: on_failure
          target: FAILED
    CUT:
      kind: Action
      action: tree_cut
      args:
        cut: '{cut}'
      transitions:
        - condition: always
          target: FAILED
    FAILED:
      kind: Action
      action: update_blackboard
      args:
        sha: '{sha}'
      transitions: []
"#
        ))
    };

    let bare = failures(&with("{{input.cut}}", "{{CUT.output.commit_sha}}"));
    assert_eq!(bare.len(), 2, "{bare:?}");
    assert!(bare[0].starts_with("CUT.args.cut: "), "{bare:?}");
    assert!(bare[1].starts_with("FAILED.args.sha: "), "{bare:?}");

    let guarded = failures(&with(
        r#"{{default input.cut ""}}"#,
        r#"{{#if CUT}}{{CUT.output.commit_sha}}{{/if}}"#,
    ));
    assert!(guarded.is_empty(), "{guarded:?}");
}
