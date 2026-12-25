//! An apply or a plan names every host it did not do.

use super::*;

const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";

/// A host of the target, named `name`; its edge is connected when `answers`
/// says how many calls fail first.
async fn host(
    w: &World,
    tenant: &TenantId,
    name: &str,
    answers: Option<usize>,
) -> (
    NodeId,
    Option<crate::infrastructure::edge::EdgeConnectionGuard>,
) {
    let mut edge = hub_edge(tenant, &[]);
    edge.display_name = name.to_string();
    w.edges.upsert(&edge).await.unwrap();
    let guard = answers.map(|fails| edge_answering(&w.registry, edge.node_id, fails).0);
    (edge.node_id, guard)
}

async fn told(w: &World, tenant: &TenantId, check: bool) -> HostStateRun {
    w.service
        .register(tenant, &manifest("All"), "user-1")
        .await
        .unwrap();
    let run = w
        .service
        .run(tenant, "motd", check, &principal())
        .await
        .unwrap();
    w.service.told(tenant, run).await
}

#[tokio::test]
async fn a_host_that_was_not_reachable_is_named() {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let _one = host(&w, &tenant, "node-1", Some(0)).await;
    let (away, _) = host(&w, &tenant, "node-2", None).await;

    let run = told(&w, &tenant, false).await;

    assert_eq!(
        run.failed_hosts, 0,
        "what an apply answers for it is not changed"
    );
    assert_eq!(run.skipped[0].0, away.to_string());
    let said = run.summary.unwrap();
    assert!(
        said.starts_with("applied to 1 of 2 hosts; node-2: not reached"),
        "{said}"
    );
    let said = told(&w, &tenant, true).await.summary.unwrap();
    assert!(
        said.starts_with("checked 1 of 2 hosts; node-2: not reached"),
        "{said}"
    );
}

#[tokio::test]
async fn a_run_that_did_every_host_has_nothing_to_say() {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let _one = host(&w, &tenant, "node-1", Some(0)).await;
    let _two = host(&w, &tenant, "node-2", Some(0)).await;

    let run = told(&w, &tenant, false).await;

    assert_eq!(run.hosts.len(), 2);
    assert!(run.skipped.is_empty());
    assert_eq!(run.summary, None);
}

/// A host has one name, whichever way it is reached: its edge's.
#[tokio::test]
async fn a_host_reached_through_a_spoke_is_named_as_its_edge_is() {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let (hub, _hub) = host(&w, &tenant, "node-1", Some(0)).await;
    let (behind, _) = host(&w, &tenant, "node-2", None).await;
    let spoke = register_spoke(&w, &tenant, hub).await;
    let names = w.service.resolver.host_names(&tenant).await;
    assert_eq!(names[&spoke.id.to_string()], "appliance-1");

    w.spokes
        .set_daemon(&tenant, &spoke.id, &behind)
        .await
        .unwrap();

    let names = w.service.resolver.host_names(&tenant).await;
    assert_eq!(names[&spoke.id.to_string()], "node-2");
    assert_eq!(names[&behind.to_string()], "node-2");
}

#[tokio::test]
async fn a_failed_host_is_named_with_its_reason_and_so_are_the_ones_after_it() {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let _one = host(&w, &tenant, "node-1", Some(1)).await;
    let _two = host(&w, &tenant, "node-2", Some(0)).await;
    let _three = host(&w, &tenant, "node-3", None).await;

    let said = told(&w, &tenant, false).await.summary.unwrap();

    assert!(
        said.starts_with("applied to 0 of 3 hosts; node-1 failed: "),
        "{said}"
    );
    assert!(said.contains("; node-2: "), "{said}");
    assert!(said.contains("; node-3: not reached"), "{said}");
}
