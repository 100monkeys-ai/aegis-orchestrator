// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a workflow's fleet step tells of a command: what it printed on each
//! host, bounded, and with no part of a value the call carried.

use super::*;

const TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
/// The most bytes of one stream, when one host answers.
const STREAM_MOST: usize = 64 * 1024;
/// More than the line that says what is missing.
const LINE: usize = 256;
const STEP_SECRET: &str = "Mk9-step-secret-marker";

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

/// The edge `node`, which does every call and prints what `prints` makes of
/// the call's arguments: its stdout and its stderr.
fn printing(
    w: &World,
    node: NodeId,
    prints: fn(&Value) -> [String; 2],
) -> crate::infrastructure::edge::EdgeConnectionGuard {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    let guard = w.registry.register(node, tx);
    let pending = w.registry.pending().clone();
    tokio::spawn(async move {
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            let [stdout, stderr] = prints(&args);
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: true,
                    exit_code: 0,
                    stdout: stdout.into_bytes(),
                    stderr: stderr.into_bytes(),
                    structured_result: None,
                    error_kind: String::new(),
                    error_message: String::new(),
                },
            );
        }
    });
    guard
}

/// What a step that runs `tool` with `args` on `node` answers of that host, as
/// the run's record holds it.
async fn told(w: &World, node: NodeId, tool: &str, args: Value) -> Value {
    let run = w
        .service
        .invoke_fleet(
            &tenant(),
            &EdgeTarget::Node(node),
            tool,
            args,
            "host-admin",
            FleetMode::Sequential,
            &principal(),
        )
        .await
        .unwrap();
    assert!(run.hosts[0].ok, "{run:?}");
    serde_json::to_value(&run.hosts[0]).unwrap()
}

#[tokio::test]
async fn a_step_tells_what_its_command_printed() {
    let w = world();
    let edge = hub_edge(&tenant(), &["cmd.run"]);
    w.edges.upsert(&edge).await.unwrap();
    let _guard = printing(&w, edge.node_id, |_| {
        let stdout = "port 2525 open\n".to_string();
        [stdout, "a warning\n".to_string()]
    });
    let args = serde_json::json!({ "command": "make" });
    let host = told(&w, edge.node_id, "cmd.run", args).await;
    assert_eq!(host["stdout"], "port 2525 open\n", "{host}");
    assert_eq!(host["stderr"], "a warning\n", "{host}");
}

#[tokio::test]
async fn a_step_tells_both_ends_of_a_long_output_without_its_secrets() {
    let w = world();
    let edge = hub_edge(&tenant(), &["cmd.run/env"]);
    w.edges.upsert(&edge).await.unwrap();
    // The value lies across the place where the beginning is cut.
    let _guard = printing(&w, edge.node_id, |args| {
        let value = args["secrets"]["registry/push#token"].as_str();
        let value = value.expect("the call carries the value");
        let before = ".".repeat(STREAM_MOST / 4 - 8);
        let after = ".".repeat(4 * STREAM_MOST);
        let long = format!("{before}{value}{after}the end");
        [long.clone(), long]
    });
    let args = serde_json::json!({
        "command": "make",
        "secrets": { "registry/push#token": STEP_SECRET },
    });
    let host = told(&w, edge.node_id, "cmd.run", args).await;
    for stream in ["stdout", "stderr"] {
        let text = host[stream].as_str().expect("the step tells the stream");
        assert!(text.starts_with("..."), "its beginning is kept");
        assert!(text.ends_with("the end"), "its end is kept");
        assert!(text.len() < STREAM_MOST + LINE, "{} bytes", text.len());
        assert!(!text.contains(&STEP_SECRET[..8]), "a part of the value");
    }
}

#[tokio::test]
async fn a_step_tells_what_its_command_printed_through_a_hub() {
    let w = world();
    let tools = [
        crate::domain::edge_spoke::SSH_HUB_CAPABILITY,
        "ssh.host.run",
    ];
    let hub = hub_edge(&tenant(), &tools);
    let member = hub_edge(&tenant(), &[]);
    for edge in [&hub, &member] {
        w.edges.upsert(edge).await.unwrap();
    }
    let spoke = register_spoke(&w, &tenant(), hub.node_id).await;
    w.spokes
        .set_daemon(&tenant(), &spoke.id, &member.node_id)
        .await
        .unwrap();
    let key = [("private_key".to_string(), KEY_MARKER.to_string())];
    w.service
        .put_secret(&tenant(), "ssh/appliance-1", key.into())
        .await
        .unwrap();
    let _guard = printing(&w, hub.node_id, |args| {
        let key = args["spoke"]["private_key"].as_str();
        let key = key.expect("the hub is sent the key");
        [format!("port 2525 open {key}\n"), String::new()]
    });
    let args = serde_json::json!({ "command": "make" });
    let host = told(&w, member.node_id, "cmd.run", args).await;
    let stdout = host["stdout"].as_str().expect("the step tells stdout");
    assert!(stdout.starts_with("port 2525 open"), "{stdout}");
    assert!(!stdout.contains(KEY_MARKER), "the key is told");
}

/// A command that printed nothing adds no empty field. Another tool tells its
/// result in its report, and what its host prints beside it is left out.
#[tokio::test]
async fn a_silent_command_and_another_tool_tell_no_output() {
    let w = world();
    let edge = hub_edge(&tenant(), &["cmd.run", "host.apply"]);
    w.edges.upsert(&edge).await.unwrap();
    let _guard = printing(&w, edge.node_id, |args| {
        let printed = args["prints"].as_str().unwrap_or_default();
        [printed.to_string(), printed.to_string()]
    });
    for (tool, args) in [
        ("cmd.run", serde_json::json!({ "command": "true" })),
        ("host.apply", serde_json::json!({ "prints": "left out" })),
    ] {
        let host = told(&w, edge.node_id, tool, args).await;
        for stream in ["stdout", "stderr"] {
            assert!(host.get(stream).is_none(), "{tool}: {host}");
        }
    }
}
