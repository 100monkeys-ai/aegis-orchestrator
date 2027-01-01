// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A command and a checkout that a hub asks of this host (ADR-157 clause 29).

use super::edge_host_run::{run, Ran};
use serde_json::json;
use std::future::pending;
use std::time::Duration;

fn shell(script: &str) -> serde_json::Value {
    json!({ "command": "/bin/sh", "args": ["-c", script] })
}

/// It is run as the host's own edge runs it, its secrets taken out of what it
/// prints, and its answer is read back whole.
#[tokio::test]
async fn a_command_answers_its_exit_and_its_output_without_its_secrets() {
    let mut args = shell("echo ${#TOKEN} $TOKEN; echo broken >&2; exit 3");
    args["env_additions"] = json!({ "TOKEN": "((secret.registry/push#token))" });
    args["secrets"] = json!({ "registry/push#token": "canary-363" });
    let asked = json!({ "tool": "cmd.run", "args": args, "deadline_secs": 30 });

    let ran = run(&asked, pending()).await.unwrap();
    let told = serde_json::to_string(&ran).unwrap();
    assert!(!told.contains("canary-363"), "{told}");

    let ran: Ran = serde_json::from_str(&told).unwrap();
    let result = ran.into_result(json!({ "hub": "hub-1" }));
    assert!(!result.ok);
    assert_eq!(result.exit_code, 3);
    assert_eq!(result.error_kind, "nonzero_exit");
    assert_eq!(result.stdout, b"10 [secret registry/push#token]\n");
    assert_eq!(result.stderr, b"broken\n");
    let session = result.structured_result.expect("the session's record");
    assert!(session.fields.contains_key("ssh_session"));
}

/// It ends at the time its hub gives it, and when its hub goes away.
#[tokio::test]
async fn a_command_ends_at_its_deadline_and_with_its_hub() {
    let asked =
        |secs: u64| json!({ "tool": "cmd.run", "args": shell("sleep 60"), "deadline_secs": secs });
    let began = std::time::Instant::now();
    let late = run(&asked(1), pending()).await.unwrap();
    let gone = tokio::time::sleep(Duration::from_millis(200));
    let left = run(&asked(60), gone).await.unwrap();
    assert!(began.elapsed() < Duration::from_secs(30));
    for (ran, kind) in [(late, "timeout"), (left, "cancelled")] {
        let result = ran.into_result(json!(null));
        assert!(!result.ok);
        assert_eq!(result.error_kind, kind);
    }
}

/// A checkout that is refused says why, and no other tool is run.
#[tokio::test]
async fn a_checkout_answers_its_report_and_no_other_tool_is_run() {
    let asked = json!({ "tool": "host.checkout", "args": { "dest": "/nowhere" } });
    let result = run(&asked, pending())
        .await
        .unwrap()
        .into_result(json!({ "hub": "hub-1" }));
    assert!(!result.ok);
    let report = result.structured_result.unwrap();
    assert!(report.fields.contains_key("error"));
    assert!(report.fields.contains_key("ssh_session"));

    let other = json!({ "tool": "host.apply", "args": {} });
    assert!(run(&other, pending()).await.is_err());
}
