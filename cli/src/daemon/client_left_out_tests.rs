// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the daemon says it left out of a run or of its events reaches the
//! command that asked, and an answer that holds everything says nothing.

use axum::extract::Path;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use super::{DaemonClient, WorkflowLogOptions};

const ALL: WorkflowLogOptions = WorkflowLogOptions {
    transitions_only: false,
    errors_only: false,
    verbose: false,
};

/// `answer`, with what was left out of it when there is something.
fn answered(mut answer: Value, left_out: Option<Value>) -> Json<Value> {
    if let Some(left_out) = left_out {
        answer["left_out"] = left_out;
    }
    Json(answer)
}

/// A client of a daemon that says it left `left_out` out of each answer.
async fn client_of(left_out: Option<Value>) -> DaemonClient {
    let of_logs = left_out.clone();
    let app = Router::new()
        .route(
            "/v1/workflows/executions/{id}",
            get(|Path(id): Path<Uuid>| async move {
                let run = json!({
                    "execution_id": id,
                    "workflow_id": Uuid::nil(),
                    "status": "failed",
                });
                answered(run, left_out)
            }),
        )
        .route(
            "/v1/workflows/executions/{id}/logs",
            get(|| async move { answered(json!({"events": []}), of_logs) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    DaemonClient::new("127.0.0.1", port).unwrap()
}

#[tokio::test]
async fn a_runs_answer_keeps_what_was_left_out_of_it() {
    let left_out = json!({"fields": ["blackboard", "state_outputs"], "needs": "workflow:logs"});
    let client = client_of(Some(left_out.clone())).await;
    let run = client.get_workflow_execution(Uuid::new_v4()).await.unwrap();
    // As `--output json` prints it.
    let printed = serde_json::to_value(&run).unwrap();
    assert_eq!(printed.get("left_out"), Some(&left_out));
}

#[tokio::test]
async fn a_runs_events_say_what_was_left_out_of_them() {
    let left_out = json!({"fields": ["output", "error"], "needs": "workflow:logs"});
    let client = client_of(Some(left_out)).await;
    let logs = client.get_workflow_logs(Uuid::new_v4(), ALL).await.unwrap();
    assert_eq!(
        logs.left_out.map(|left_out| left_out.to_string()),
        Some("Left out: output, error (needs the scope workflow:logs)".to_string())
    );
}

#[tokio::test]
async fn an_answer_that_holds_everything_says_nothing_of_it() {
    let client = client_of(None).await;
    let run = client.get_workflow_execution(Uuid::new_v4()).await.unwrap();
    let printed = serde_json::to_value(&run).unwrap();
    assert_eq!(printed.get("left_out"), None);
    let logs = client.get_workflow_logs(Uuid::new_v4(), ALL).await.unwrap();
    assert_eq!(logs.left_out, None);
}
