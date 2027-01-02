// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a plan sends a host. Until an apply of exactly this version was
//! approved for that host, the plan sends none of the commands the state
//! names, and its answer names each of them; after it, a plan checks them.

use super::*;
use crate::application::host_apply_handoff::approved_apply_id;

const APPROVAL: uuid::Uuid = uuid::Uuid::from_u128(654);
const TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
const NOT_CHECKED: &str = "not checked: this version is not approved yet";

const COMMANDS: &str = r#"
    - { id: motd, kind: file, path: /etc/motd, content: "hi" }
    - { id: by-unless, kind: command, run: [touch, /run-a], unless: [guard-a] }
    - { id: by-onlyif, kind: command, run: [touch, /run-b], onlyif: guard-b }
    - { id: by-creates, kind: command, run: touch /run-c, creates: /run-c }
    - { id: last, kind: sysctl, key: vm.swappiness, value: 10 }
"#;

const ALL_IDS: [&str; 5] = ["motd", "by-unless", "by-onlyif", "by-creates", "last"];

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn state(target: &str, resources: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  target: {target}\n  resources:{resources}"
    )
}

/// A host that finds every resource it was sent in place.
fn in_place(_: &str, args: &Value) -> Value {
    let resources: Vec<Value> = args["state"]["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            serde_json::json!({
                "id": r["id"], "kind": r["kind"], "status": "ok", "diff": "in place",
            })
        })
        .collect();
    serde_json::json!({
        "check": args["check"], "changed": 0, "failed": 0, "resources": resources,
    })
}

fn ids(resources: &Value) -> Vec<&str> {
    resources
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["id"].as_str())
        .collect()
}

/// The ids of the resources one call sent.
fn sent_ids(call: &(String, Value)) -> Vec<&str> {
    ids(&call.1["state"]["resources"])
}

/// The ids a host's answer reports as not checked.
fn not_checked(run: &HostRun) -> Vec<&str> {
    run.report.as_ref().unwrap()["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["diff"].as_str().unwrap().starts_with(NOT_CHECKED))
        .filter_map(|r| r["id"].as_str())
        .collect()
}

async fn host(w: &World) -> NodeId {
    let e = hub_edge(&tenant(), &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
    w.edges.upsert(&e).await.unwrap();
    e.node_id
}

async fn save(w: &World, target: &str, resources: &str) {
    w.service
        .register(&tenant(), &state(target, resources), "user-1")
        .await
        .unwrap();
}

/// A member whose own host none of the states here names.
fn off_host(w: &World, n: u128, store: &Arc<InMemoryHostApplyStore>) -> Arc<HostStateService> {
    member(w, node(n), node(900 + n), store)
}

#[tokio::test]
async fn an_edge_enrolled_again_is_sent_no_command_until_its_next_approval() {
    let w = world();
    let a = host(&w).await;
    save(&w, &format!("{{ Node: {a} }}"), COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = off_host(&w, 9, &store);
    let (guard, sent) = fake_hub(&w, a, in_place);
    me.run(&tenant(), "motd", false, &principal())
        .await
        .unwrap();

    w.edges.0.lock()[0].enrolled_at += chrono::Duration::seconds(60);
    let plan = me.run(&tenant(), "motd", true, &principal()).await.unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    assert!(sent_ids(&sent[0]).contains(&"by-unless"), "the apply");
    assert!(!sent_ids(&sent[1]).contains(&"by-unless"), "the plan");
    assert!(not_checked(&plan.hosts[0]).contains(&"by-unless"));
}

#[tokio::test]
async fn a_plan_of_a_version_not_approved_sends_no_command_and_names_each() {
    let w = world();
    let a = host(&w).await;
    let (guard, sent) = fake_hub(&w, a, in_place);
    save(&w, &format!("{{ Node: {a} }}"), COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());

    let run = off_host(&w, 9, &store)
        .run(&tenant(), "motd", true, &principal())
        .await
        .unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent_ids(&sent[0]), ["motd", "last"]);
    let text = sent[0].1.to_string();
    assert!(!text.contains("guard-"), "{text}");
    assert!(!text.contains("/run-"), "{text}");

    let report = run.hosts[0].report.as_ref().unwrap();
    assert_eq!(ids(&report["resources"]), ALL_IDS, "in the state's order");
    assert_eq!(
        not_checked(&run.hosts[0]),
        ["by-unless", "by-onlyif", "by-creates"]
    );
    for (i, would) in [
        (1, "touch /run-a"),
        (2, "touch /run-b"),
        (3, "touch /run-c"),
    ] {
        let diff = report["resources"][i]["diff"].as_str().unwrap();
        assert!(diff.contains(would), "what an apply would do: {diff}");
    }
    assert_eq!((run.changed_hosts, run.failed_hosts), (0, 0));
    let answer = serde_json::to_value(&run).unwrap();
    assert_eq!(answer["not_checked_hosts"], 1, "{answer}");
}

/// The last step of a deploy: the version it applied, planned by any member.
#[tokio::test]
async fn a_plan_of_an_applied_version_checks_every_resource_on_any_member() {
    let w = world();
    let a = host(&w).await;
    let (guard, sent) = fake_hub(&w, a, in_place);
    save(&w, &format!("{{ Node: {a} }}"), COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());

    let applied = off_host(&w, 9, &store)
        .run(&tenant(), "motd", false, &principal())
        .await
        .unwrap();
    assert_eq!(applied.failed_hosts, 0, "{applied:?}");
    let run = off_host(&w, 7, &store)
        .run(&tenant(), "motd", true, &principal())
        .await
        .unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    assert_eq!(sent_ids(&sent[1]), ALL_IDS);
    assert_eq!(sent[1].1["check"], true);
    assert!(not_checked(&run.hosts[0]).is_empty(), "{run:?}");
    let answer = serde_json::to_value(&run).unwrap();
    assert!(answer.get("not_checked_hosts").is_none(), "{answer}");
}

#[tokio::test]
async fn an_update_is_a_version_of_its_own_and_is_not_approved_by_the_one_before() {
    let w = world();
    let a = host(&w).await;
    let (guard, sent) = fake_hub(&w, a, in_place);
    let target = format!("{{ Node: {a} }}");
    save(&w, &target, COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = off_host(&w, 9, &store);
    me.run(&tenant(), "motd", false, &principal())
        .await
        .unwrap();

    save(&w, &target, &COMMANDS.replace("guard-a", "guard-z")).await;
    let run = me.run(&tenant(), "motd", true, &principal()).await.unwrap();

    drop(guard);
    assert_eq!(run.version, 2);
    assert_eq!(sent_ids(&sent.await.unwrap()[1]), ["motd", "last"]);
    assert_eq!(not_checked(&run.hosts[0]).len(), 3);
}

/// A state's target may name more hosts than when it was applied.
#[tokio::test]
async fn an_approval_for_one_host_is_none_for_another() {
    let w = world();
    let a = host(&w).await;
    let (guard_a, sent_a) = fake_hub(&w, a, in_place);
    save(&w, "All", COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = off_host(&w, 9, &store);
    me.run(&tenant(), "motd", false, &principal())
        .await
        .unwrap();

    let b = host(&w).await;
    let (guard_b, sent_b) = fake_hub(&w, b, in_place);
    let run = me.run(&tenant(), "motd", true, &principal()).await.unwrap();

    drop((guard_a, guard_b));
    assert_eq!(sent_ids(&sent_a.await.unwrap()[1]), ALL_IDS);
    assert_eq!(sent_ids(&sent_b.await.unwrap()[0]), ["motd", "last"]);
    for h in &run.hosts {
        let expected = if h.node_id == b.to_string() { 3 } else { 0 };
        assert_eq!(not_checked(h).len(), expected, "{h:?}");
    }
}

/// A hub plans on behalf of its spoke under the same rule.
#[tokio::test]
async fn a_hub_is_sent_a_spokes_commands_only_once_their_version_is_approved() {
    let w = world();
    let hub = host(&w).await;
    let (guard, sent) = fake_hub(&w, hub, in_place);
    let spoke = register_spoke(&w, &tenant(), hub).await;
    w.service
        .put_secret(
            &tenant(),
            "ssh/appliance-1",
            [("private_key".to_string(), KEY_MARKER.to_string())].into(),
        )
        .await
        .unwrap();
    save(&w, &format!("{{ Node: {} }}", spoke.id), COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = off_host(&w, 9, &store);

    let before = me.run(&tenant(), "motd", true, &principal()).await.unwrap();
    me.run(&tenant(), "motd", false, &principal())
        .await
        .unwrap();
    let after = me.run(&tenant(), "motd", true, &principal()).await.unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    assert!(sent.iter().all(|(tool, _)| tool == SSH_HOST_APPLY));
    assert_eq!(sent_ids(&sent[0]), ["motd", "last"]);
    assert_eq!(sent_ids(&sent[2]), ALL_IDS);
    assert_eq!(not_checked(&before.hosts[0]).len(), 3);
    assert!(not_checked(&after.hosts[0]).is_empty());
}

/// Without a store of applies nothing says a version was approved.
#[tokio::test]
async fn a_node_that_keeps_no_applies_plans_no_command() {
    let w = world();
    let a = host(&w).await;
    let (guard, sent) = fake_hub(&w, a, in_place);
    save(&w, &format!("{{ Node: {a} }}"), COMMANDS).await;

    let run = w
        .service
        .run(&tenant(), "motd", true, &principal())
        .await
        .unwrap();

    drop(guard);
    assert_eq!(sent_ids(&sent.await.unwrap()[0]), ["motd", "last"]);
    assert_eq!(not_checked(&run.hosts[0]).len(), 3);
}

/// Every other kind is checked by the host's own programs, so it is planned
/// before any approval; a kind added later is named here, or is not planned.
#[tokio::test]
async fn every_kind_that_starts_nothing_of_the_states_is_planned_before_approval() {
    const READ: &str = r#"
    - { id: file, kind: file, path: /etc/motd, content: "hi" }
    - { id: directory, kind: directory, path: /srv/a }
    - { id: package, kind: package, name: python3 }
    - { id: service, kind: service, name: caddy, running: true, watch: [file] }
    - { id: user, kind: user, name: aegis, groups: [docker] }
    - { id: group, kind: group, name: aegis }
    - { id: sysctl, kind: sysctl, key: vm.swappiness, value: 10 }
    - { id: firewall, kind: firewall, rule: allow 443/tcp }
    - { id: pod, kind: pod, name: web, user: aegis, spec: "kind: Pod" }
    - { id: certificate, kind: certificate, pki: pki/issue/web, openbao: "https://bao", role_id: ((secret.role)), secret_id: ((secret.id)), common_name: web, cert_path: /etc/web.crt, key_path: /etc/web.key }
  secrets: { role: "pki/web#role", id: "pki/web#id" }
"#;
    let w = world();
    let a = host(&w).await;
    let (guard, sent) = fake_hub(&w, a, in_place);
    let fields =
        [("role", "role-value"), ("id", "id-value")].map(|(k, v)| (k.to_string(), v.to_string()));
    w.service
        .put_secret(&tenant(), "pki/web", fields.into())
        .await
        .unwrap();
    save(&w, &format!("{{ Node: {a} }}"), READ).await;

    let run = w
        .service
        .run(&tenant(), "motd", true, &principal())
        .await
        .unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    let mut planned = sent_ids(&sent[0]);
    assert!(not_checked(&run.hosts[0]).is_empty(), "{run:?}");
    planned.push("command");
    planned.sort_unstable();
    let mut kinds = crate::domain::host_state::RESOURCE_KINDS.to_vec();
    kinds.sort_unstable();
    assert_eq!(planned, kinds, "every kind but `command`, and no other");
}

/// The host's own programs take a name as an argument: one they would read
/// as an option is not a name, and is not sent before an approval.
#[tokio::test]
async fn a_name_a_program_would_read_as_an_option_is_not_planned_before_approval() {
    const OPTIONS: &str = r#"
    - { id: package, kind: package, name: "-o=x" }
    - { id: service, kind: service, name: "--host=x" }
    - { id: user, kind: user, name: "-x" }
    - { id: group, kind: group, name: "-x" }
    - { id: file-owner, kind: file, path: /etc/motd, content: "hi", owner: "-x" }
    - { id: directory-group, kind: directory, path: /srv/a, group: "-x" }
    - { id: pod, kind: pod, name: web, user: "-x", spec: "kind: Pod" }
    - { id: by-vars, kind: service, name: "((vars.unit))" }
    - { id: by-facts, kind: service, name: "((facts.none|--host=x))" }
    - { id: motd, kind: file, path: /etc/motd, content: "-x" }
  vars: { unit: "--host=x" }
"#;
    let w = world();
    let a = host(&w).await;
    let (guard, sent) = fake_hub(&w, a, in_place);
    save(&w, &format!("{{ Node: {a} }}"), OPTIONS).await;

    let run = w
        .service
        .run(&tenant(), "motd", true, &principal())
        .await
        .unwrap();

    drop(guard);
    assert_eq!(sent_ids(&sent.await.unwrap()[0]), ["motd"]);
    assert_eq!(not_checked(&run.hosts[0]).len(), 9, "{run:?}");
}

/// One yes is for every host its apply began with, those it never came to
/// too: after it stopped at the second host, a plan checks the third and the
/// fourth.
#[tokio::test]
async fn a_plan_checks_the_hosts_an_approved_apply_stopped_before() {
    let w = world();
    let mut hosts = Vec::new();
    for _ in 0..4 {
        hosts.push(host(&w).await);
    }
    let (a, b, rest) = (hosts[0], hosts[1], [hosts[2], hosts[3]]);
    save(&w, "All", COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = off_host(&w, 9, &store);
    let (guard_a, _) = fake_hub(&w, a, in_place);
    // B fails the apply, and answers the plan after it.
    let (guard_b, _) = edge_answering(&w.registry, b, 1);
    let (guard_c, sent_c) = fake_hub(&w, rest[0], in_place);
    let (guard_d, sent_d) = fake_hub(&w, rest[1], in_place);

    let applied = me
        .run_approved(&tenant(), "motd", &principal(), None, None, APPROVAL)
        .await
        .unwrap();
    assert_eq!(applied.failed_hosts, 1, "it stops at B: {applied:?}");
    let plan = me.run(&tenant(), "motd", true, &principal()).await.unwrap();

    drop((guard_a, guard_b, guard_c, guard_d));
    for sent in [sent_c.await.unwrap(), sent_d.await.unwrap()] {
        assert_eq!(sent.len(), 1, "the apply never came to it: {sent:?}");
        assert_eq!(sent[0].1["check"], true);
        assert_eq!(sent_ids(&sent[0]), ALL_IDS);
    }
    let rest = rest.map(|h| h.to_string());
    let told: Vec<&HostRun> = plan
        .hosts
        .iter()
        .filter(|h| rest.contains(&h.node_id))
        .collect();
    assert_eq!(told.len(), 2, "{plan:?}");
    for h in told {
        assert!(not_checked(h).is_empty(), "{h:?}");
    }
}

/// Whoever registers a spoke names its daemon, so the name proves nothing. A
/// spoke registered since the approval has an id the apply did not begin
/// with, and is sent no command, though its daemon's id is one it began with.
#[tokio::test]
async fn a_spoke_registered_since_that_names_a_covered_daemon_is_sent_no_command() {
    let w = world();
    let hub = host(&w).await;
    // Its own edge is away, now and at the plan.
    let away = host(&w).await;
    let (guard, sent) = fake_hub(&w, hub, in_place);
    save(&w, "All", COMMANDS).await;
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = off_host(&w, 9, &store);
    // The approved apply began with both hosts and stopped at the hub.
    let mut row = HostApply::new(
        approved_apply_id(APPROVAL),
        hub.to_string(),
        tenant(),
        "motd".into(),
        1,
        node(9),
        "user-1".into(),
    );
    row.planned = vec![hub.to_string(), away.to_string()];
    store.open_once(&row).await.unwrap();

    let spoke = register_spoke(&w, &tenant(), hub).await;
    w.spokes
        .set_daemon(&tenant(), &spoke.id, &away)
        .await
        .unwrap();
    let key = [("private_key".to_string(), KEY_MARKER.to_string())].into();
    w.service
        .put_secret(&tenant(), "ssh/appliance-1", key)
        .await
        .unwrap();
    let plan = me.run(&tenant(), "motd", true, &principal()).await.unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    let through: Vec<&(String, Value)> = sent
        .iter()
        .filter(|(tool, _)| tool == SSH_HOST_APPLY)
        .collect();
    assert_eq!(through.len(), 1, "{sent:?}");
    assert_eq!(sent_ids(through[0]), ["motd", "last"]);
    let reached = plan
        .hosts
        .iter()
        .find(|h| h.node_id == spoke.id.to_string())
        .expect("the host is reached through the spoke");
    assert_eq!(not_checked(reached).len(), 3, "{reached:?}");
}
