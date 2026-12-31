// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A REST action route answers a tool's own refusal with the status and the
//! code the read routes give the same cause, and `POST /v1/seal/invoke`
//! answers it as before.

use super::*;
use crate::application::tool_invocation_service::approval_gate_tests::{harness, Harness};
use crate::application::tool_invocation_service::enrollment_door_tests::sent_to_the_route;
use crate::domain::seal_session::AttestingCredential;

const UPDATE: &str = "aegis.host_state.update";

fn motd(name: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: {name} }}\nspec:\n  \
         target: {{ Node: {} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: hi }}\n",
        NodeId::new()
    )
}

/// A node with the host states and the spokes of an empty [`world`].
async fn node() -> Harness {
    let w = world();
    let mut h = harness().await;
    let spokes = ManageSpokesService::new(w.edges.clone(), w.spokes.clone());
    h.service = h
        .service
        .with_host_state_service(w.host_states.clone())
        .with_spoke_service(Arc::new(spokes));
    h
}

async fn at_route(
    h: &Harness,
    tool: &str,
    bound: &[(&str, &str)],
    arguments: Value,
) -> (u16, Value) {
    let person = AttestingCredential::Interactive;
    let client = Some("zaru-client");
    let run = ExecutionId::new();
    let (status, body) = sent_to_the_route(h, run, person, client, tool, bound, arguments).await;
    (status.as_u16(), body)
}

#[tokio::test]
async fn an_update_of_a_host_state_that_does_not_exist_answers_404() {
    let h = node().await;
    let arguments = json!({ "name": "nowhere", "manifest_yaml": motd("nowhere") });
    let (status, body) = at_route(&h, UPDATE, &[("name", "nowhere")], arguments).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        body,
        json!({ "status": 404, "code": "not_found", "message": "no host state named nowhere" })
    );
}

#[tokio::test]
async fn a_tools_refusal_at_its_route_has_the_status_of_its_cause() {
    let h = node().await;
    let nobody = NodeId::new().to_string();
    let id = nobody.as_str();
    let named = [("name", "nowhere")];
    let other = json!({ "name": "nowhere", "manifest_yaml": motd("elsewhere") });
    for (tool, bound, arguments, expected, code) in [
        (UPDATE, &named[..], other, 400, "bad_request"),
        (
            "aegis.host_state.create",
            &[][..],
            json!({ "manifest_yaml": "kind: nothing" }),
            400,
            "bad_request",
        ),
        (
            "aegis.host_state.archive",
            &named[..],
            json!({ "name": "nowhere" }),
            404,
            "not_found",
        ),
        (
            "aegis.host_state.plan",
            &named[..],
            json!({ "name": "nowhere" }),
            404,
            "not_found",
        ),
        // Refused while its card is made, before anybody is asked.
        (
            "aegis.host_state.apply",
            &named[..],
            json!({ "name": "nowhere" }),
            404,
            "not_found",
        ),
        (
            "aegis.edge.spoke.delete",
            &[("spoke_id", id)][..],
            json!({ "spoke_id": id }),
            404,
            "not_found",
        ),
        (
            "aegis.edge.spoke.delete",
            &[("spoke_id", "x")][..],
            json!({ "spoke_id": "x" }),
            400,
            "bad_request",
        ),
        // Its hub is no edge of the workspace.
        (
            "aegis.edge.spoke.register",
            &[][..],
            registration("db", NodeId::new()),
            400,
            "bad_request",
        ),
    ] {
        let (status, body) = at_route(&h, tool, bound, arguments).await;
        assert_eq!(status, expected, "{tool}: {body}");
        assert_eq!(body["code"], code, "{tool}: {body}");
        assert!(body["message"].is_string(), "{tool}: {body}");
    }
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn a_change_that_is_made_still_answers_200() {
    let h = node().await;
    let arguments = json!({ "manifest_yaml": motd("motd") });
    let (status, body) = at_route(&h, "aegis.host_state.create", &[], arguments).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["host_state"]["version"], 1, "{body}");
}

#[tokio::test]
async fn the_invoke_route_answers_a_tools_refusal_as_before() {
    let h = node().await;
    let token = h.session_for(ExecutionId::new()).await;
    let arguments = json!({ "name": "nowhere", "manifest_yaml": motd("nowhere") });
    let answer = h.route_tool(&token, UPDATE, arguments, None).await.unwrap();
    assert_eq!(
        answer,
        json!({ "tool": UPDATE, "error": "no host state named nowhere" })
    );
}
