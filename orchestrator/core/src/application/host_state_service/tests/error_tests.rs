// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a host says of its failure is told in a bounded form, and with no part
//! of a value its call carried, wherever that stands to the cut.

use super::*;

const TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
const CUT_AT: usize = 4 * 1024;
const TOKEN: &str = "Mk7-enrollment-token-marker";
const STEP_SECRET: &str = "Mk9-step-secret-marker";

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

/// The edge `node`, which fails every call and says of it what `says` makes of
/// the call's arguments.
fn failing(
    w: &World,
    node: NodeId,
    says: fn(&Value) -> String,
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
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: false,
                    exit_code: 1,
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: None,
                    error_kind: "failed".into(),
                    error_message: says(&args),
                },
            );
        }
    });
    guard
}

/// A long error in which `value` lies across the place it is cut at.
fn across(value: &Value) -> String {
    let value = value.as_str().expect("the call carries the value");
    format!(
        "{}{value}{}",
        ".".repeat(CUT_AT - 8),
        ".".repeat(3 * 1024 * 1024)
    )
}

/// `host`'s error is short, and holds no part of `value`.
fn told_short(host: &HostRun, value: &str) {
    assert!(!host.ok);
    let said = host.error.as_deref().unwrap_or_default();
    assert!(said.starts_with("..."), "its beginning is kept");
    assert!(said.len() < CUT_AT + 16, "{} bytes", said.len());
    assert!(!said.contains(&value[..8]), "a part of the value is told");
}

/// A hub that says the spoke's key, and the spoke registered with it.
async fn hub_that_says(w: &World, says: fn(&Value) -> String) -> (NodeId, impl Sized) {
    let hub = hub_edge(&tenant(), &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub).await.unwrap();
    w.service
        .put_secret(
            &tenant(),
            "ssh/appliance-1",
            [("private_key".to_string(), KEY_MARKER.to_string())].into(),
        )
        .await
        .unwrap();
    let spoke = register_spoke(w, &tenant(), hub.node_id).await;
    (spoke.id, failing(w, hub.node_id, says))
}

#[tokio::test]
async fn a_long_error_of_a_plan_or_an_apply_is_cut_after_its_values_are_taken_out() {
    let w = world();
    let (spoke, _guard) = hub_that_says(&w, |args| across(&args["spoke"]["private_key"])).await;
    w.service
        .register(
            &tenant(),
            &manifest(&format!("{{ Node: {spoke} }}")),
            "user-1",
        )
        .await
        .unwrap();
    for check in [true, false] {
        let run = w.service.run(&tenant(), "motd", check, &principal()).await;
        told_short(&run.unwrap().hosts[0], KEY_MARKER);
    }

    // An apply that a cluster splits by host.
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = member(&w, node(9), node(900), &store);
    let split = me.apply_split(&tenant(), "motd", &principal(), None).await;
    told_short(&split.unwrap().hosts[0], KEY_MARKER);
}

#[tokio::test]
async fn a_long_error_of_a_bootstrap_is_cut_after_the_token_is_taken_out() {
    let w = world();
    let (spoke, _guard) = hub_that_says(&w, |args| across(&args["enrollment_token"])).await;
    let token = crate::domain::secrets::SensitiveString::new(TOKEN.to_string());
    let by = principal();
    let host = w
        .service
        .bootstrap_spoke(&tenant(), &spoke, &release(), &token, false, &by)
        .await;
    told_short(&host.unwrap(), TOKEN);
}

#[tokio::test]
async fn a_long_error_of_a_step_is_cut_after_its_secrets_are_taken_out() {
    let w = world();
    let edge = hub_edge(&tenant(), &["cmd.run/env"]);
    w.edges.upsert(&edge).await.unwrap();
    let _guard = failing(&w, edge.node_id, |args| {
        across(&args["secrets"]["registry/push#token"])
    });
    let args = serde_json::json!({
        "command": "make",
        "secrets": { "registry/push#token": STEP_SECRET },
    });
    let run = w
        .service
        .invoke_fleet(
            &tenant(),
            &EdgeTarget::Node(edge.node_id),
            "cmd.run",
            args,
            "host-admin",
            FleetMode::Sequential,
            &principal(),
        )
        .await;
    told_short(&run.unwrap().hosts[0], STEP_SECRET);
}

#[tokio::test]
async fn a_long_error_of_a_read_of_facts_is_cut() {
    let w = world();
    let edge = hub_edge(&tenant(), &[]);
    w.edges.upsert(&edge).await.unwrap();
    let _guard = failing(&w, edge.node_id, |_| across(&Value::from("no value")));
    let (hosts, _) = w
        .service
        .host_facts(
            &tenant(),
            &EdgeTarget::Node(edge.node_id),
            &serde_json::json!({ "groups": ["memory"] }),
            "host-admin",
            &principal(),
        )
        .await
        .unwrap();
    let said = hosts[0].error.as_deref().unwrap_or_default();
    assert!(said.starts_with("...") && said.len() < CUT_AT + 16);
}
