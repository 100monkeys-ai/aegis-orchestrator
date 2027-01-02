//! One host state for several hosts, each with its own values.

use super::*;

const TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";

/// A pod whose text, and the path of whose secret, name the host's own value.
fn state(hosts: &[(NodeId, &str)]) -> String {
    let values: String = hosts
        .iter()
        .map(|(id, name)| format!("    \"{id}\": {{ member_name: {name} }}\n"))
        .collect();
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: core }}\nspec:\n  \
         target: All\n  host_vars:\n{values}  secrets:\n    \
         role: \"((vars.member_name))/core#role_id\"\n  resources:\n    \
         - id: core\n      kind: pod\n      name: core\n      user: aegis\n      \
         spec: \"((vars.member_name)) ((secret.role))\"\n"
    )
}

type Sent = Arc<parking_lot::Mutex<Vec<(NodeId, Value)>>>;

/// Records what each host is sent; `sick` fails.
fn host(
    w: &World,
    id: NodeId,
    sick: bool,
    sent: &Sent,
) -> crate::infrastructure::edge::EdgeConnectionGuard {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
    let guard = w.registry.register(id, tx);
    let pending = w.registry.pending().clone();
    let sent = sent.clone();
    tokio::spawn(async move {
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            sent.lock().push((id, args));
            let report = serde_json::json!({ "changed": 1, "failed": usize::from(sick) });
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: !sick,
                    exit_code: i32::from(sick),
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: crate::application::edge::json_value_to_prost_struct(report)
                        .ok(),
                    error_kind: if sick {
                        "apply_failed".into()
                    } else {
                        String::new()
                    },
                    error_message: if sick {
                        "not healthy".into()
                    } else {
                        String::new()
                    },
                },
            );
        }
    });
    guard
}

async fn store_role(w: &World, tenant: &TenantId, member: &str) {
    w.service
        .put_secret(
            tenant,
            &format!("{member}/core"),
            [("role_id".to_string(), format!("role-of-{member}"))].into(),
        )
        .await
        .unwrap();
}

/// The text of the pod a host was sent.
fn pod_of(args: &Value) -> &str {
    args["state"]["resources"][0]["spec"].as_str().unwrap()
}

/// Two hosts, the platform's member off both, and what they are sent.
async fn two(
    sick: bool,
) -> (
    World,
    TenantId,
    [NodeId; 2],
    Sent,
    Vec<crate::infrastructure::edge::EdgeConnectionGuard>,
) {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let sent = Sent::default();
    let mut ids = [node(0); 2];
    let mut guards = Vec::new();
    for slot in ids.iter_mut() {
        let edge = hub_edge(&tenant, &[]);
        *slot = edge.node_id;
        w.edges.upsert(&edge).await.unwrap();
        guards.push(host(&w, edge.node_id, sick, &sent));
    }
    (w, tenant, ids, sent, guards)
}

/// Both ways an apply runs: on a node that keeps no rows of applies, and on
/// a member that splits them.
fn both(w: &World) -> [Arc<HostStateService>; 2] {
    let store = Arc::new(InMemoryHostApplyStore::default());
    let alone = HostStateService::new(
        w.service.repo.clone(),
        w.service.resolver.clone(),
        w.service.dispatcher.clone(),
        w.service.secrets.clone(),
    );
    [Arc::new(alone), member(w, node(9), node(8), &store)]
}

#[tokio::test]
async fn one_apply_gives_each_host_its_own_values_and_its_own_secret() {
    let (w, tenant, [a, b], sent, _guards) = two(false).await;
    store_role(&w, &tenant, "one").await;
    store_role(&w, &tenant, "two").await;
    let yaml = state(&[(a, "one"), (b, "two")]);
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();

    for service in both(&w) {
        sent.lock().clear();
        let run = service
            .run(&tenant, "core", false, &principal())
            .await
            .unwrap();

        assert_eq!((run.hosts.len(), run.failed_hosts), (2, 0), "{run:?}");
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "each host is sent it once");
        for (id, args) in &sent {
            let member = if *id == a { "one" } else { "two" };
            assert_eq!(pod_of(args), format!("{member} role-of-{member}"));
            assert_eq!(args["state"]["resources"][1]["id"], "core:healthy");
        }
    }

    sent.lock().clear();
    let plan = w
        .service
        .run(&tenant, "core", true, &principal())
        .await
        .unwrap();
    assert_eq!(
        (plan.hosts.len(), plan.not_checked_hosts),
        (2, 2),
        "{plan:?}"
    );
    for (_, args) in sent.lock().iter() {
        let resources = args["state"]["resources"].as_array().unwrap();
        let waits = resources.iter().any(|r| r["kind"] == "command");
        assert!(!waits, "a plan waits for nothing: {args}");
        assert!(!args.to_string().contains("role-of-"), "{args}");
    }
}

/// A text nobody approved is planned with each host's own values, and with no
/// secret of any host.
#[tokio::test]
async fn a_comparison_gives_each_host_its_own_values_and_no_secret() {
    let (w, tenant, [a, b], sent, _guards) = two(false).await;
    store_role(&w, &tenant, "one").await;
    store_role(&w, &tenant, "two").await;
    let yaml = state(&[(a, "one"), (b, "two")]);
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();
    let motd =
        "    - { id: motd, kind: file, path: /etc/motd, content: \"((vars.member_name))\" }\n";
    let changed = format!("{yaml}{motd}");

    let found = w
        .service
        .compare(&tenant, "core", &changed, &principal())
        .await
        .unwrap();

    assert!(found.active.is_none() && !found.is_same());
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    for (id, args) in &sent {
        let resources = args["state"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1, "the pod holds a secret: {args}");
        let member = if *id == a { "one" } else { "two" };
        assert_eq!(resources[0]["content"], member);
        assert!(!args.to_string().contains("role-of-"), "{args}");
    }
}

/// A plan says how the new version differs from the last one as each host was
/// given it, and says it once for hosts where the same differs.
#[tokio::test]
async fn a_plan_compares_each_host_with_what_it_was_given_last() {
    let (w, tenant, [a, b], _sent, _guards) = two(false).await;
    store_role(&w, &tenant, "one").await;
    store_role(&w, &tenant, "two").await;
    let yaml = state(&[(a, "one"), (b, "two")]);
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();
    let service = &both(&w)[1];
    service
        .run(&tenant, "core", false, &principal())
        .await
        .unwrap();

    let same = service
        .run(&tenant, "core", true, &principal())
        .await
        .unwrap();
    assert_eq!(same.compared.len(), 1, "{:?}", same.compared);
    assert_eq!(same.compared[0].version, Some(1));
    assert_eq!(same.compared[0].hosts.len(), 2);
    assert!(same.compared[0].resources.is_empty(), "{:?}", same.compared);

    let motd =
        "    - { id: motd, kind: file, path: /etc/motd, content: \"((vars.member_name))\" }\n";
    let changed = format!("{yaml}{motd}");
    w.service
        .register(&tenant, &changed, "user-1")
        .await
        .unwrap();
    let plan = service
        .run(&tenant, "core", true, &principal())
        .await
        .unwrap();
    assert_eq!(plan.compared.len(), 2, "{:?}", plan.compared);
    for (host, member) in [(a, "one"), (b, "two")] {
        let told = plan.compared.iter().find(|c| c.hosts == [host.to_string()]);
        let told = told.expect("each host is compared");
        assert_eq!(told.version, Some(1));
        assert_eq!(told.resources.len(), 1, "{told:?}");
        assert_eq!(told.resources[0]["changes"][0]["to"], member, "{told:?}");
    }
}

/// Its person reads every value of every host, or is not asked.
#[tokio::test]
async fn the_card_shows_each_host_with_its_values() {
    let (w, tenant, [a, b], _sent, _guards) = two(false).await;
    let spec = |yaml: &str| HostStateManifest::parse(yaml).unwrap().spec;
    let shown = spec(&state(&[(a, "one"), (b, "two")]));
    let card = w.service.apply_card(&tenant, &shown).await.unwrap();
    let values = card.host_vars.expect("the state has values per host");
    for (id, member) in [(a, "one"), (b, "two")] {
        let line = format!("({id}): member_name=\"{member}\"");
        assert!(values.contains(&line), "{values}");
    }

    let none = w.service.apply_card(&tenant, &spec(&manifest("All"))).await;
    assert_eq!(none.unwrap().host_vars, None);
    let missing = spec(&state(&[(a, "one")]));
    let refused = w.service.apply_card(&tenant, &missing).await.unwrap_err();
    assert!(refused.to_string().contains(&b.to_string()), "{refused}");
    let long = "x".repeat(crate::domain::tool_approval::SUMMARY_ARGUMENT_CHARS);
    let long = spec(&state(&[(a, long.as_str()), (b, "two")]));
    let refused = w.service.apply_card(&tenant, &long).await.unwrap_err();
    assert!(
        refused.to_string().contains("nobody was asked"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_host_that_does_not_become_healthy_ends_the_apply_and_the_next_is_named() {
    let (w, tenant, [a, b], sent, _guards) = two(true).await;
    store_role(&w, &tenant, "one").await;
    store_role(&w, &tenant, "two").await;
    let yaml = state(&[(a, "one"), (b, "two")]);
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();

    for service in both(&w) {
        sent.lock().clear();
        let run = service
            .run(&tenant, "core", false, &principal())
            .await
            .unwrap();

        assert_eq!(run.failed_hosts, 1, "{run:?}");
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 1, "the next host is left as it is");
        assert_eq!(run.skipped.len(), 1, "{run:?}");
        let next = if sent[0].0 == a { b } else { a };
        assert_eq!(run.skipped[0].0, next.to_string());
    }
}

#[tokio::test]
async fn a_host_with_no_entry_or_a_secret_that_cannot_be_read_sends_nothing_to_any() {
    let (w, tenant, [a, b], sent, _guards) = two(false).await;
    store_role(&w, &tenant, "one").await;
    for (yaml, needle) in [
        (state(&[(a, "one")]), b.to_string()),
        (state(&[(a, "one"), (b, "two")]), "two/core".to_string()),
    ] {
        w.service.register(&tenant, &yaml, "user-1").await.unwrap();
        for service in both(&w) {
            let refused = service.run(&tenant, "core", false, &principal()).await;
            let said = refused.unwrap_err().to_string();
            assert!(said.contains(&needle), "{said}");
        }
    }
    assert!(sent.lock().is_empty(), "no host was sent anything");
}

/// Two servers with values of their own, the second away.
async fn one_away() -> (
    World,
    TenantId,
    [NodeId; 2],
    Sent,
    Vec<crate::infrastructure::edge::EdgeConnectionGuard>,
) {
    let (w, tenant, [a, b], sent, mut guards) = two(false).await;
    store_role(&w, &tenant, "one").await;
    store_role(&w, &tenant, "two").await;
    let yaml = state(&[(a, "one"), (b, "two")]);
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();
    drop(guards.pop());
    (w, tenant, [a, b], sent, guards)
}

/// A state that names its servers changes none of them while one stays away
/// (aegis-architecture Q-24).
#[tokio::test(start_paused = true)]
async fn an_apply_that_names_its_servers_waits_for_one_that_is_away_and_then_changes_none() {
    let (w, tenant, [a, b], sent, _guards) = one_away().await;

    for service in both(&w) {
        let began = tokio::time::Instant::now();
        let refused = service.run(&tenant, "core", false, &principal()).await;
        let waited = began.elapsed();

        let said = refused.unwrap_err().to_string();
        assert!(said.contains("nothing was applied"), "{said}");
        assert!(said.contains(&b.to_string()), "{said}");
        assert!(!said.contains(&a.to_string()), "{said}");
        let limit = Duration::from_secs(300);
        assert!(waited >= limit && waited < limit * 2, "{waited:?}");
    }
    assert!(sent.lock().is_empty(), "no server was sent anything");
}

#[tokio::test(start_paused = true)]
async fn an_apply_goes_on_to_every_server_once_the_one_that_was_away_is_back() {
    let (w, tenant, [_, b], sent, _guards) = one_away().await;
    let by = principal();

    for service in both(&w) {
        sent.lock().clear();
        let comes_back = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            host(&w, b, false, &sent)
        };
        let (_guard, run) = tokio::join!(comes_back, service.run(&tenant, "core", false, &by));

        let run = run.unwrap();
        assert_eq!((run.hosts.len(), run.failed_hosts), (2, 0), "{run:?}");
        assert!(run.skipped.is_empty(), "{run:?}");
        assert_eq!(sent.lock().len(), 2);
    }
}

/// What a person approved is the version from before the wait.
#[tokio::test(start_paused = true)]
async fn an_apply_whose_state_changed_while_it_waited_sends_nothing() {
    let (w, tenant, [a, b], sent, _guards) = one_away().await;
    let service = &both(&w)[1];
    let by = principal();
    let other = state(&[(a, "one"), (b, "three")]);
    let changes = async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        w.service.register(&tenant, &other, "user-1").await.unwrap();
        host(&w, b, false, &sent)
    };

    let (_guard, run) = tokio::join!(changes, service.run(&tenant, "core", false, &by));

    let refused = run.unwrap_err();
    assert!(matches!(refused, HostStateError::Moved(_)), "{refused}");
    assert!(sent.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_apply_to_one_server_by_its_id_waits_for_it_and_says_what_would_reach_it() {
    let (w, tenant, [_, b], sent, _guards) = one_away().await;
    let yaml = manifest(&format!("{{ Node: {b} }}"));
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();
    let began = tokio::time::Instant::now();

    let refused = w.service.run(&tenant, "motd", false, &principal()).await;

    let said = refused.unwrap_err().to_string();
    assert!(began.elapsed() >= Duration::from_secs(300));
    assert!(said.contains(&b.to_string()), "{said}");
    assert!(said.contains("no spoke entry on another hub"), "{said}");
    assert!(sent.lock().is_empty());
}

/// A machine that is switched off holds up neither an apply to all machines
/// nor a plan.
#[tokio::test(start_paused = true)]
async fn an_apply_to_all_machines_and_a_plan_wait_for_none() {
    let (w, tenant, [_, b], _sent, _guards) = one_away().await;
    let yaml = manifest("All");
    w.service.register(&tenant, &yaml, "user-1").await.unwrap();

    for service in both(&w) {
        for (name, check) in [("motd", false), ("core", true)] {
            let began = tokio::time::Instant::now();
            let run = service.run(&tenant, name, check, &principal()).await;
            let run = run.unwrap();
            assert!(began.elapsed() < Duration::from_secs(5), "{name}");
            assert_eq!(run.hosts.len(), 1, "{run:?}");
            assert_eq!(run.skipped[0].0, b.to_string(), "{run:?}");
        }
    }
}
