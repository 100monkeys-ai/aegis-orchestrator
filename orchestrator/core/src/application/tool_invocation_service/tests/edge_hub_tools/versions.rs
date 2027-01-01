// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis.host_state.get` reads any stored version of a host state and what
//! changed between two (zaru ITEM-2333): every registration is kept, and an
//! agent reads them as a person does.

use super::*;

fn motd(node: &impl std::fmt::Display, text: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {{ Node: {node} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: {text} }}\n"
    )
}

async fn host_state(w: &World, sub: &str, tool: &str, mut args: Value) -> Value {
    let id = identity(sub);
    let answer = w
        .service
        .invoke_aegis_host_state_tool(tool, &mut args, ExecutionId::new(), Some(&id), &scope(sub))
        .await;
    match answer {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

#[tokio::test]
async fn get_reads_an_older_version_of_a_host_state_and_what_changed_since() {
    let w = world();
    let host = edge(&tenant(ALICE), &[]);
    w.edges.upsert(&host).await.unwrap();
    let first = motd(&host.node_id, "hi");
    let second = motd(&host.node_id, "hello");
    let saved = host_state(
        &w,
        ALICE,
        "aegis.host_state.create",
        json!({ "manifest_yaml": first }),
    )
    .await;
    assert_eq!(saved["host_state"]["version"], 1, "{saved}");
    let saved = host_state(
        &w,
        ALICE,
        "aegis.host_state.update",
        json!({ "name": "motd", "manifest_yaml": second }),
    )
    .await;
    assert_eq!(saved["host_state"]["version"], 2, "{saved}");

    // The active version, as before, and every stored one without its text.
    let active = host_state(&w, ALICE, "aegis.host_state.get", json!({ "name": "motd" })).await;
    assert_eq!(active["host_state"]["version"], 2, "{active}");
    let listed = active["versions"].as_array().expect("versions");
    assert_eq!(listed.len(), 2, "{active}");
    assert_eq!(listed[0]["version"], 2, "{active}");
    assert_eq!(listed[0]["status"], "active", "{active}");
    assert_eq!(listed[1]["version"], 1, "{active}");
    assert_eq!(listed[1]["status"], "archived", "{active}");
    assert_eq!(listed[1]["created_by"], ALICE, "{active}");
    assert!(listed[1].get("manifest_yaml").is_none(), "{active}");
    assert!(active.get("compared").is_none(), "{active}");

    // An older version, whole.
    let older = host_state(
        &w,
        ALICE,
        "aegis.host_state.get",
        json!({ "name": "motd", "version": 1 }),
    )
    .await;
    assert_eq!(older["host_state"]["version"], 1, "{older}");
    assert_eq!(older["host_state"]["status"], "archived", "{older}");
    assert_eq!(older["host_state"]["resources"], 1, "{older}");
    let text = older["host_state"]["manifest_yaml"].as_str().unwrap();
    assert!(text.contains("content: hi"), "{older}");

    // What changed from it to the active one.
    let compared = host_state(
        &w,
        ALICE,
        "aegis.host_state.get",
        json!({ "name": "motd", "against": 1 }),
    )
    .await;
    assert_eq!(compared["host_state"]["version"], 2, "{compared}");
    assert_eq!(compared["compared"]["from"], 1, "{compared}");
    assert_eq!(compared["compared"]["to"], 2, "{compared}");
    assert_eq!(compared["compared"]["changed"], true, "{compared}");
    let diff = compared["compared"]["diff"].as_str().unwrap();
    let has = |sign: &str, text: &str| {
        diff.lines()
            .any(|line| line.starts_with(sign) && line.contains(text))
    };
    assert!(has("- ", "content: hi"), "{diff}");
    assert!(has("+ ", "content: hello"), "{diff}");
    assert!(has("  ", "kind: HostState"), "{diff}");

    // A version that was never stored is refused by naming those that were.
    let missing = host_state(
        &w,
        ALICE,
        "aegis.host_state.get",
        json!({ "name": "motd", "version": 7 }),
    )
    .await;
    assert_eq!(
        missing["error"], "motd has no version 7; it has 2, 1",
        "{missing}"
    );
    let unreadable = host_state(
        &w,
        ALICE,
        "aegis.host_state.get",
        json!({ "name": "motd", "version": "first" }),
    )
    .await;
    assert!(
        unreadable["error"]
            .as_str()
            .is_some_and(|e| e.contains("`version`")),
        "{unreadable}"
    );

    // Another workspace reads none of them.
    let bobs = host_state(
        &w,
        BOB,
        "aegis.host_state.get",
        json!({ "name": "motd", "version": 1 }),
    )
    .await;
    assert!(bobs["error"].as_str().is_some(), "{bobs}");
    assert!(bobs.get("versions").is_none(), "{bobs}");
    assert!(bobs.get("host_state").is_none(), "{bobs}");
}
