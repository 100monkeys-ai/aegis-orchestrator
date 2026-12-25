// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What is sent through a hub. A hub is given a spoke's key, and what is to
//! be done there, as the edge it was when the spoke was registered with it.

use super::*;

const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
const APPLIANCES: &str = "{ Selector: { tags: [ { Has: appliance } ] } }";
const ONE_SECRET: &str = r#"
    - { id: token, kind: file, path: /etc/token, content: "((secret.token))" }
  secrets: { token: "web#token" }
"#;

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

/// A hub, and the keys and secrets the tests' states use.
async fn hub(w: &World) -> NodeId {
    let hub = hub_edge(&tenant(), &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub).await.unwrap();
    for (path, field, value) in [
        ("ssh/appliance-1", "private_key", KEY_MARKER),
        ("web", "token", "Mk9-token-value"),
    ] {
        w.service
            .put_secret(
                &tenant(),
                path,
                [(field.to_string(), value.to_string())].into(),
            )
            .await
            .unwrap();
    }
    hub.node_id
}

/// The edge `id` is enrolled again, with another key.
async fn enrol_again(w: &World, id: NodeId) {
    let mut edge = w.edges.get(&id).await.unwrap().unwrap();
    edge.public_key = vec![9; 32];
    edge.enrolled_at = chrono::Utc::now();
    w.edges.upsert(&edge).await.unwrap();
}

#[tokio::test]
async fn a_hub_enrolled_again_is_sent_nothing_for_a_spoke_until_it_is_registered_again() {
    let w = world();
    let hub = hub(&w).await;
    let spoke = register_spoke(&w, &tenant(), hub).await;
    w.service
        .register(&tenant(), &state_with(APPLIANCES, ONE_SECRET), "user-1")
        .await
        .unwrap();
    let (guard, sent) = fake_hub(&w, hub, all_in_place);
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = member(&w, node(9), node(900), &store);
    let run = |check: bool| {
        let me = me.clone();
        async move {
            me.run(&tenant(), "motd", check, &principal())
                .await
                .unwrap()
        }
    };
    for check in [false, true] {
        let reached = run(check).await;
        assert!(reached.hosts[0].ok, "{reached:?}");
    }

    enrol_again(&w, hub).await;
    for check in [true, false] {
        let refused = run(check).await;
        assert_eq!(refused.hosts[0].node_id, spoke.id.to_string());
        assert!(!refused.hosts[0].ok, "{refused:?}");
        let said = refused.hosts[0].error.as_deref().unwrap_or_default();
        assert!(said.contains("register the spoke again"), "{said}");
    }

    w.spokes.delete(&tenant(), &spoke.id).await.unwrap();
    register_spoke(&w, &tenant(), hub).await;
    let reached = run(true).await;
    assert!(reached.hosts[0].ok, "{reached:?}");

    drop(guard);
    let sent: Vec<String> = sent
        .await
        .unwrap()
        .iter()
        .map(|(_, args)| args.to_string())
        .collect();
    assert_eq!(sent.len(), 3, "nothing between the two registrations");
    assert!(sent.iter().all(|args| args.contains(KEY_MARKER)));
    assert!(sent[1].contains("Mk9-token-value"));
    assert!(
        !sent[2].contains("Mk9-"),
        "the version was approved for the spoke as it was registered before"
    );
}

#[tokio::test]
async fn a_hub_enrolled_again_bootstraps_no_spoke_registered_before() {
    let w = world();
    let hub = hub(&w).await;
    let spoke = register_spoke(&w, &tenant(), hub).await;
    let (guard, sent) = fake_hub(&w, hub, all_in_place);
    let token =
        crate::domain::secrets::SensitiveString::new("Mk7-enrollment-token-marker".to_string());

    enrol_again(&w, hub).await;
    let refused = w
        .service
        .bootstrap_spoke(
            &tenant(),
            &spoke.id,
            &release(),
            &token,
            false,
            &principal(),
        )
        .await
        .unwrap();

    assert!(!refused.ok, "{refused:?}");
    let said = refused.error.as_deref().unwrap_or_default();
    assert!(said.contains("register the spoke again"), "{said}");
    drop(guard);
    assert!(sent.await.unwrap().is_empty());
    let stored = w.spokes.get(&tenant(), &spoke.id).await.unwrap().unwrap();
    assert_eq!(stored.daemon, None);
}
