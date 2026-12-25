//! `execution.steps` of `aegis.workflow.status`: what a run did, state by
//! state, with the last lines of a state that failed (zaru ITEM-1982).
//!
//! Read from the run's stored events, because the run's blackboard keeps
//! only a state's last visit and no times. It gives a caller nothing it
//! could not read before: the same answer's blackboard holds each state's
//! whole output once the run ends.
//!
//! **Masking.** A step's output has every `((secret.PATH#FIELD))` value it
//! was given replaced before it leaves the node that ran it
//! (`domain::workspace_secrets::scrub`). Here the user info of every URL is
//! replaced too, before a line is cut.

use serde_json::{json, Map, Value};

use crate::application::git_clone_executor::redact_git_output;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{gate_posted_at, WorkflowExecutionRepository};
use crate::domain::workflow::WorkflowExecutionEventRecord;

/// The most lines of a failed state's stdout, and of its stderr, answered.
const LAST_LINES: usize = 40;

/// The most bytes of them.
const LAST_BYTES: usize = 4096;

/// The events read at once.
const PAGE: usize = 500;

/// Set `execution.steps` on a status answer. An answer with no run gets
/// none, and neither does a run whose events could not be read: that is
/// logged, and the rest of the answer stands.
pub(super) async fn add_steps(repo: &dyn WorkflowExecutionRepository, answer: &mut Value) {
    let Some(run) = answer.get_mut("execution").and_then(Value::as_object_mut) else {
        return;
    };
    let text = |key: &str| run.get(key).and_then(Value::as_str).unwrap_or_default();
    let Ok(id) = uuid::Uuid::parse_str(text("execution_id")) else {
        return;
    };
    let status = text("status").to_string();
    let mut steps = Steps::default();
    let mut offset = 0;
    loop {
        let events = match repo
            .find_events_by_execution(ExecutionId(id), PAGE, offset)
            .await
        {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(
                    workflow_execution_id = %id,
                    %error,
                    "a run's events were not read; its status answers no steps"
                );
                return;
            }
        };
        events.iter().for_each(|event| steps.take(event));
        if events.len() < PAGE {
            break;
        }
        offset += PAGE;
    }
    run.insert("steps".to_string(), Value::Array(steps.ended(&status)));
}

/// A run's steps, built from its events in sequence order: one for each
/// visit to a state, in the order the states were entered.
#[derive(Default)]
struct Steps(Vec<Map<String, Value>>);

impl Steps {
    fn take(&mut self, event: &WorkflowExecutionEventRecord) {
        let Some(name) = event.payload.get("state_name").and_then(Value::as_str) else {
            return;
        };
        match event.event_type.as_str() {
            "WorkflowStateEntered" => {
                let mut step = Map::new();
                step.insert("name".to_string(), json!(name));
                step.insert("started_at".to_string(), json!(gate_posted_at(event)));
                self.0.push(step);
            }
            "WorkflowStateExited" => {
                // Two states may run at once, so an exit ends the open visit
                // of its own state, not the last one entered.
                let open = self
                    .0
                    .iter_mut()
                    .rev()
                    .find(|step| step["name"] == name && !step.contains_key("status"));
                if let Some(step) = open {
                    step.insert("ended_at".to_string(), json!(gate_posted_at(event)));
                    let output = event.payload.get("output").unwrap_or(&Value::Null);
                    step.append(&mut outcome(output));
                }
            }
            _ => {}
        }
    }

    /// The steps of a run whose status is `run_status`. A state still open
    /// when its run failed is the one that failed only when no other could
    /// be; otherwise it is `unfinished`, which claims nothing.
    fn ended(self, run_status: &str) -> Vec<Value> {
        let open = self.0.iter().filter(|s| !s.contains_key("status")).count();
        let blamed = self
            .0
            .iter()
            .any(|step| step.get("status").and_then(Value::as_str) == Some("failed"));
        let left = match run_status {
            "completed" => "unfinished",
            "cancelled" => "cancelled",
            "failed" if open == 1 && !blamed => "failed",
            "failed" => "unfinished",
            _ => "running",
        };
        self.0
            .into_iter()
            .map(|mut step| {
                step.entry("status").or_insert_with(|| json!(left));
                Value::Object(step)
            })
            .collect()
    }
}

/// How a finished state ended, from the output it left.
fn outcome(output: &Value) -> Map<String, Value> {
    let failed = output.get("status").and_then(Value::as_str) == Some("failed");
    let containers: Vec<Value> = output
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(container)
        .collect();
    let mut step = Map::new();
    let status = if failed { "failed" } else { "succeeded" };
    step.insert("status".to_string(), json!(status));
    if let Some(code) = exit_code(output) {
        step.insert("exit_code".to_string(), json!(code));
    }
    if failed {
        step.append(&mut said(output));
    }
    if !containers.is_empty() {
        step.insert("containers".to_string(), Value::Array(containers));
    }
    step
}

/// One container of a state that ran several at once.
fn container(result: &Value) -> Option<Value> {
    let name = result.get("name").and_then(Value::as_str)?;
    let code = exit_code(result)?;
    let mut container = Map::new();
    let status = if code == 0 { "succeeded" } else { "failed" };
    container.insert("name".to_string(), json!(name));
    container.insert("status".to_string(), json!(status));
    container.insert("exit_code".to_string(), json!(code));
    if let Some(took) = result.get("duration_ms").and_then(Value::as_u64) {
        container.insert("duration_ms".to_string(), json!(took));
    }
    if code != 0 {
        container.append(&mut said(result));
    }
    Some(Value::Object(container))
}

/// A state's exit code, when it has one: a container's, or a coding
/// harness's (ITEM-918).
fn exit_code(output: &Value) -> Option<i64> {
    [
        "/exit_code",
        "/output/exit_code",
        "/output/harness/exit_code",
    ]
    .iter()
    .find_map(|at| output.pointer(at).and_then(Value::as_i64))
}

/// What a failed state left to read: the last lines it wrote, and its error.
fn said(output: &Value) -> Map<String, Value> {
    let text = |key: &str| {
        output
            .get(key)
            .or_else(|| output.get("output").and_then(|inner| inner.get(key)))
            .and_then(Value::as_str)
            .and_then(last_lines)
    };
    let mut said = Map::new();
    let mut lines = Map::new();
    for stream in ["stdout", "stderr"] {
        if let Some(end) = text(stream) {
            lines.insert(stream.to_string(), json!(end));
        }
    }
    if !lines.is_empty() {
        said.insert("last_lines".to_string(), Value::Object(lines));
    }
    if let Some(error) = text("error") {
        said.insert("error".to_string(), json!(error));
    }
    said
}

/// The end of `text`, masked, at whole lines; `None` when it is blank. A
/// last line too long to answer whole is cut at its start, marked with `…`.
fn last_lines(text: &str) -> Option<String> {
    let masked = redact_git_output(text, &[]);
    let masked = masked.trim_end();
    let last = masked.lines().next_back()?;
    if last.len() > LAST_BYTES {
        let mut from = last.len() - LAST_BYTES;
        while !last.is_char_boundary(from) {
            from += 1;
        }
        return Some(format!("…{}", &last[from..]));
    }
    let mut kept = Vec::new();
    let mut bytes = 0;
    for line in masked.lines().rev().take(LAST_LINES) {
        bytes += line.len() + 1;
        if bytes > LAST_BYTES + 1 {
            break;
        }
        kept.push(line);
    }
    kept.reverse();
    Some(kept.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{last_lines, Steps, LAST_BYTES, LAST_LINES};
    use crate::domain::workflow::WorkflowExecutionEventRecord;
    use serde_json::{json, Value};

    /// A stored event at second `second` of the run, as the worker reports
    /// it: its own time is in the payload, and the row was kept later.
    fn event(
        second: i64,
        event_type: &str,
        state: &str,
        output: Value,
    ) -> WorkflowExecutionEventRecord {
        WorkflowExecutionEventRecord {
            sequence: second,
            event_type: event_type.to_string(),
            state_name: None,
            iteration_number: None,
            payload: json!({
                "state_name": state,
                "output": output,
                "timestamp": format!("2026-12-23T10:00:{second:02}Z"),
            }),
            recorded_at: chrono::Utc::now(),
        }
    }

    fn entered(second: i64, state: &str) -> WorkflowExecutionEventRecord {
        event(second, "WorkflowStateEntered", state, Value::Null)
    }

    fn exited(second: i64, state: &str, output: Value) -> WorkflowExecutionEventRecord {
        event(second, "WorkflowStateExited", state, output)
    }

    /// A ContainerRun state's output, as the worker leaves it.
    fn ran(exit_code: i64, stdout: &str, stderr: &str) -> Value {
        json!({
            "status": if exit_code == 0 { "success" } else { "failed" },
            "output": { "exit_code": exit_code, "stdout": stdout, "stderr": stderr },
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
        })
    }

    fn steps(run_status: &str, events: &[WorkflowExecutionEventRecord]) -> Vec<Value> {
        let mut steps = Steps::default();
        events.iter().for_each(|event| steps.take(event));
        steps.ended(run_status)
    }

    #[test]
    fn each_step_answers_its_name_status_and_times_and_only_a_failed_one_its_lines() {
        let answered = steps(
            "failed",
            &[
                entered(1, "BUILD"),
                exited(3, "BUILD", ran(0, "built", "a warning")),
                entered(3, "TEST"),
                exited(
                    9,
                    "TEST",
                    ran(101, "test a ... FAILED\n", "error: test failed"),
                ),
            ],
        );
        assert_eq!(
            answered,
            vec![
                json!({
                    "name": "BUILD",
                    "status": "succeeded",
                    "started_at": "2026-12-23T10:00:01Z",
                    "ended_at": "2026-12-23T10:00:03Z",
                    "exit_code": 0,
                }),
                json!({
                    "name": "TEST",
                    "status": "failed",
                    "started_at": "2026-12-23T10:00:03Z",
                    "ended_at": "2026-12-23T10:00:09Z",
                    "exit_code": 101,
                    "last_lines": {
                        "stdout": "test a ... FAILED",
                        "stderr": "error: test failed",
                    },
                }),
            ]
        );
    }

    /// A state visited twice is two steps, and states that run at once each
    /// end with their own exit.
    #[test]
    fn every_visit_is_its_own_step_and_an_exit_ends_its_own_state() {
        let answered = steps(
            "running",
            &[
                entered(1, "LINT"),
                entered(1, "TEST"),
                exited(2, "LINT", ran(1, "", "bad")),
                entered(3, "LINT"),
                exited(4, "TEST", ran(0, "", "")),
            ],
        );
        let seen: Vec<_> = answered
            .iter()
            .map(|step| {
                (
                    step["name"].as_str().unwrap(),
                    step["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("LINT", "failed"),
                ("TEST", "succeeded"),
                ("LINT", "running")
            ]
        );
        assert!(answered[2].get("ended_at").is_none(), "{answered:?}");
    }

    /// A state that threw, on its timeout for one, never exits.
    #[test]
    fn a_state_left_open_is_blamed_only_when_no_other_can_be() {
        let status = |run: &str, events: &[WorkflowExecutionEventRecord]| {
            steps(run, events).last().unwrap()["status"].clone()
        };
        let alone = [entered(1, "TEST")];
        assert_eq!(status("failed", &alone), "failed");
        assert_eq!(status("cancelled", &alone), "cancelled");
        assert_eq!(status("running", &alone), "running");

        let two_open = [entered(1, "LINT"), entered(1, "TEST")];
        assert_eq!(status("failed", &two_open), "unfinished");

        let another_failed = [
            entered(1, "LINT"),
            entered(1, "TEST"),
            exited(2, "LINT", ran(1, "", "bad")),
        ];
        assert_eq!(status("failed", &another_failed), "unfinished");
    }

    #[test]
    fn a_state_of_several_containers_answers_each_and_the_failed_ones_lines() {
        let output = json!({
            "status": "failed",
            "output": {},
            "results": [
                { "name": "unit", "exit_code": 0, "stdout": "ok", "stderr": "", "duration_ms": 5 },
                { "name": "e2e", "exit_code": 2, "stdout": "no page", "stderr": "", "duration_ms": 7 },
            ],
        });
        let answered = steps("failed", &[entered(1, "TEST"), exited(2, "TEST", output)]);
        assert_eq!(
            answered[0]["containers"],
            json!([
                { "name": "unit", "status": "succeeded", "exit_code": 0, "duration_ms": 5 },
                {
                    "name": "e2e",
                    "status": "failed",
                    "exit_code": 2,
                    "duration_ms": 7,
                    "last_lines": { "stdout": "no page" },
                },
            ])
        );
        assert!(answered[0].get("last_lines").is_none(), "{answered:?}");
    }

    /// A harness's code is one level down and it has no stderr; a state that
    /// never started has an error and no output.
    #[test]
    fn a_failed_harness_and_a_state_that_never_started_answer_what_they_have() {
        let answered = steps(
            "failed",
            &[
                entered(1, "CODE"),
                exited(
                    2,
                    "CODE",
                    json!({
                        "status": "failed",
                        "output": { "harness": { "exit_code": 3 }, "stdout": "gave up" },
                    }),
                ),
                entered(3, "DEPLOY"),
                exited(
                    4,
                    "DEPLOY",
                    json!({ "status": "failed", "error": "the environment was refused" }),
                ),
            ],
        );
        assert_eq!(answered[0]["exit_code"], 3);
        assert_eq!(answered[0]["last_lines"], json!({ "stdout": "gave up" }));
        assert_eq!(answered[1]["error"], "the environment was refused");
        assert!(answered[1].get("exit_code").is_none(), "{answered:?}");
        assert!(answered[1].get("last_lines").is_none(), "{answered:?}");
    }

    #[test]
    fn the_end_is_whole_lines_within_both_limits() {
        assert_eq!(last_lines(" \n\n"), None);
        let many: Vec<String> = (1..=100).map(|n| format!("line {n}")).collect();
        assert_eq!(
            last_lines(&many.join("\n")).unwrap(),
            many[100 - LAST_LINES..].join("\n")
        );
        let wide = format!("{}\n{}\nend", "a".repeat(3000), "b".repeat(3000));
        assert_eq!(
            last_lines(&wide).unwrap(),
            format!("{}\nend", "b".repeat(3000))
        );
        let one = last_lines(&"é".repeat(LAST_BYTES)).unwrap();
        assert_eq!(one, format!("…{}", "é".repeat(LAST_BYTES / 2)));
    }

    /// Masked before it is cut: no cut can leave part of what is masked.
    #[test]
    fn a_urls_user_info_never_reaches_a_line() {
        let line = "fatal: https://bot:hunter2@example.com/r.git not found";
        assert_eq!(
            last_lines(line).unwrap(),
            "fatal: https://[REDACTED]@example.com/r.git not found"
        );
        let long = format!("{}@example.com/r.git", "p".repeat(LAST_BYTES));
        let cut = last_lines(&format!("https://bot:{long}")).unwrap();
        assert_eq!(cut, "https://[REDACTED]@example.com/r.git");
    }
}
