// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider registrations (AEGIS ADR-157 D11, the Update of 2026-12-07): a
//! provider is a registration naming an MCP server and its resource kinds,
//! not code. A `ProviderState` is valid only against the registration its
//! `spec.provider` names, and its plan and apply resolve each kind through
//! that registration.

use super::*;
use crate::domain::provider_state::ProviderStateManifest;
use serde_json::json;

/// The platform's Cloudflare registration as migration 074 seeds it.
fn cloudflare() -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "cloudflare",
        "server": "cloudflare",
        "kinds": [
            { "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" },
            { "kind": "lb_monitor", "mode": "code", "tool": "execute", "generator": "cloudflare" },
            { "kind": "lb_pool", "mode": "code", "tool": "execute", "generator": "cloudflare" },
            { "kind": "load_balancer", "mode": "code", "tool": "execute", "generator": "cloudflare" },
        ],
    }))
    .expect("the seeded registration deserialises")
}

/// A workspace's own server (ADR-137), mapped tool by tool.
fn labels() -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "gh-labels",
        "server": "github-ab12cd34",
        "description": "Labels on our repositories",
        "kinds": [{
            "kind": "label", "mode": "tools",
            "identity": ["owner", "repo", "name"],
            "read": "get_label", "create": "create_label",
            "update": "update_label", "delete": "delete_label",
        }, {
            "kind": "milestone", "mode": "tools",
            "identity": ["owner", "repo", "title"],
            "read": "get_milestone", "create": "create_milestone",
        }],
    }))
    .expect("a tools registration deserialises")
}

const LABELS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: repo-labels }
spec:
  provider: gh-labels
  resources:
    - { id: bug, kind: label, owner: acme, repo: web, name: bug, color: d73a4a, description: "Something is broken" }
    - { id: old, kind: label, owner: acme, repo: web, name: wontfix, state: absent }
"#;

const DNS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zaru-dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }
"#;

#[test]
fn the_seeded_cloudflare_registration_and_a_tools_registration_are_valid() {
    assert_eq!(cloudflare().problems(), Vec::<String>::new());
    assert_eq!(labels().problems(), Vec::<String>::new());
    assert!(cloudflare().uses_generator("cloudflare"));
    assert!(!labels().uses_generator("cloudflare"));
}

#[test]
fn a_bad_registration_is_refused_with_every_problem() {
    let bad: ProviderRegistrationSpec = serde_json::from_value(json!({
        "name": "Bad Name",
        "server": "",
        "kinds": [
            { "kind": "x", "mode": "code", "tool": "execute", "generator": "route53" },
            { "kind": "waf_rule", "mode": "code", "tool": "execute", "generator": "cloudflare" },
            { "kind": "x", "mode": "tools", "identity": [], "read": "", "create": "github.create" },
            { "kind": "Bad-Kind", "mode": "tools", "identity": ["id"], "read": "get", "create": "make" },
        ],
    }))
    .unwrap();
    let p = bad.problems();
    for needle in [
        "name \"Bad Name\"",
        "server",
        "generator \"route53\"",
        "does not generate \"waf_rule\"",
        "duplicate kind \"x\"",
        "identity",
        "read",
        "\"github.create\"",
        "kind \"Bad-Kind\"",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
    let empty: ProviderRegistrationSpec =
        serde_json::from_value(json!({ "name": "e", "server": "s", "kinds": [] })).unwrap();
    assert!(empty
        .problems()
        .iter()
        .any(|x| x.contains("at least one kind")));
}

/// The hard-coded provider list is gone: a state naming a provider that is
/// not registered in its workspace is refused, whatever the name.
#[test]
fn a_state_naming_no_registered_provider_is_refused() {
    let m = ProviderStateManifest::from_yaml(DNS_STATE).unwrap();
    let p = m.problems(None);
    assert!(
        p.iter()
            .any(|x| x.contains("\"cloudflare\" is not a provider registered in this workspace")),
        "{p:?}"
    );
    assert!(ProviderStateManifest::parse(DNS_STATE, Some(&cloudflare())).is_ok());
}

#[test]
fn a_kind_must_be_one_of_the_registrations_kinds() {
    let wrong = LABELS_STATE.replace(
        "kind: label, owner: acme, repo: web, name: bug",
        "kind: dns_record, owner: acme, repo: web, name: bug",
    );
    let p = ProviderStateManifest::parse(&wrong, Some(&labels())).unwrap_err();
    assert!(
        p.iter()
            .any(|x| x.contains("kind \"dns_record\" is not one of label, milestone")),
        "{p:?}"
    );
    // And Cloudflare's own kinds are its registration's, not a constant.
    let narrowed = ProviderRegistrationSpec {
        kinds: cloudflare()
            .kinds
            .into_iter()
            .filter(|k| k.kind != "dns_record")
            .collect(),
        ..cloudflare()
    };
    let p = ProviderStateManifest::parse(DNS_STATE, Some(&narrowed)).unwrap_err();
    assert!(p.iter().any(|x| x.contains("kind \"dns_record\"")), "{p:?}");
}

#[test]
fn a_tools_kind_needs_its_identity_and_a_delete_tool_for_absent() {
    let missing = LABELS_STATE.replace(
        "owner: acme, repo: web, name: bug",
        "owner: acme, name: bug",
    );
    let p = ProviderStateManifest::parse(&missing, Some(&labels())).unwrap_err();
    assert!(p.iter().any(|x| x.contains("needs repo")), "{p:?}");

    let absent_milestone = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: ms }
spec:
  provider: gh-labels
  account_id: 7f696bea9939feff1d6d2d902be9bc3c
  resources:
    - { id: v1, kind: milestone, owner: acme, repo: web, title: v1, state: absent }
"#;
    let p = ProviderStateManifest::parse(absent_milestone, Some(&labels())).unwrap_err();
    assert!(p.iter().any(|x| x.contains("no delete tool")), "{p:?}");
    assert!(p.iter().any(|x| x.contains("account_id")), "{p:?}");
}

/// A code-mode kind is one call of the registration's code tool with the
/// generated code, on the registration's server.
#[test]
fn a_code_kind_is_one_call_of_the_registrations_code_tool() {
    let m = ProviderStateManifest::parse(DNS_STATE, Some(&cloudflare())).unwrap();
    let calls = m.calls(&cloudflare(), true);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "api");
    match &calls[0].1 {
        ProviderCall::Execute { tool, args } => {
            assert_eq!(tool, "execute");
            let code = args["code"].as_str().unwrap();
            assert!(code.starts_with("async () => {"), "{code}");
            assert!(code.contains(r#""check":true"#), "{code}");
        }
        other => panic!("expected an execute call, got {other:?}"),
    }
}

/// A tools-mode kind reads by its identity and converges with the
/// registration's own tools.
#[test]
fn a_tools_kind_converges_with_the_registrations_tools() {
    let m = ProviderStateManifest::parse(LABELS_STATE, Some(&labels())).unwrap();
    let calls = m.calls(&labels(), false);
    assert_eq!(calls.len(), 2);
    let ProviderCall::Converge(bug) = &calls[0].1 else {
        panic!("expected a converge call: {:?}", calls[0].1)
    };
    assert_eq!(bug.read, "get_label");
    assert_eq!(bug.create, "create_label");
    assert_eq!(bug.update.as_deref(), Some("update_label"));
    assert_eq!(bug.delete.as_deref(), Some("delete_label"));
    assert_eq!(
        bug.identity,
        json!({ "owner": "acme", "repo": "web", "name": "bug" })
    );
    assert_eq!(
        bug.declared,
        json!({ "owner": "acme", "repo": "web", "name": "bug", "color": "d73a4a", "description": "Something is broken" })
    );
    assert!(bug.present);
    let ProviderCall::Converge(old) = &calls[1].1 else {
        panic!("expected a converge call")
    };
    assert!(!old.present);
}

#[test]
fn a_converge_writes_only_the_difference() {
    let m = ProviderStateManifest::parse(LABELS_STATE, Some(&labels())).unwrap();
    let calls = m.calls(&labels(), false);
    let (ProviderCall::Converge(bug), ProviderCall::Converge(old)) = (&calls[0].1, &calls[1].1)
    else {
        panic!("expected converge calls")
    };

    assert_eq!(bug.decide(None), ToolStep::Create(bug.declared.clone()));
    // Fields the provider adds and the state does not declare are not a
    // difference.
    let same = json!({ "id": 9, "url": "https://x", "owner": "acme", "repo": "web", "name": "bug",
        "color": "d73a4a", "description": "Something is broken" });
    assert_eq!(bug.decide(Some(&same)), ToolStep::InPlace);
    let mut drifted = same.clone();
    drifted["color"] = json!("ffffff");
    assert_eq!(
        bug.decide(Some(&drifted)),
        ToolStep::Update {
            args: bug.declared.clone(),
            fields: vec!["color".to_string()],
        }
    );
    assert_eq!(old.decide(None), ToolStep::AbsentAlready);
    assert_eq!(
        old.decide(Some(&json!({ "name": "wontfix" }))),
        ToolStep::Delete(old.identity.clone())
    );

    let no_update = ToolConverge {
        update: None,
        ..bug.clone()
    };
    match no_update.decide(Some(&drifted)) {
        ToolStep::Refused(sentence) => assert!(sentence.contains("no update tool"), "{sentence}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A workspace's Kubernetes registration (zaru ITEM-935) on the maintained
/// server containers/kubernetes-mcp-server v0.2.0, whose `resources_*` tools
/// take any kind: each kind fixes its apiVersion and kind, and lays its
/// fields out as the manifest the write tool takes as text.
fn kubernetes() -> ProviderRegistrationSpec {
    let kind = |kind: &str, api: &str, object_kind: &str, namespaced: bool, fields: Value| {
        let mut identity = vec!["name"];
        let mut metadata = json!({ "name": { "$field": "name" } });
        if namespaced {
            identity.push("namespace");
            metadata["namespace"] = json!({ "$field": "namespace" });
        }
        let mut object = json!({ "apiVersion": api, "kind": object_kind, "metadata": metadata });
        for (k, v) in fields.as_object().unwrap() {
            object[k] = v.clone();
        }
        json!({
            "kind": kind, "mode": "tools", "identity": identity,
            "read": "resources_get", "create": "resources_create_or_update",
            "update": "resources_create_or_update", "delete": "resources_delete",
            "shape": {
                "args": { "apiVersion": api, "kind": object_kind },
                "object": object,
                "object_argument": "resource",
                "absent": { "code": 404 },
            },
        })
    };
    let rbac = "rbac.authorization.k8s.io/v1";
    let rules = json!({ "rules": { "$field": "rules" } });
    let binding =
        json!({ "roleRef": { "$field": "role_ref" }, "subjects": { "$field": "subjects" } });
    serde_json::from_value(json!({
        "name": "kubernetes",
        "server": "kubernetes-ab12cd34",
        "kinds": [
            kind("service_account", "v1", "ServiceAccount", true, json!({})),
            kind("config_map", "v1", "ConfigMap", true, json!({ "data": { "$field": "data" } })),
            kind("role", rbac, "Role", true, rules.clone()),
            kind("role_binding", rbac, "RoleBinding", true, binding.clone()),
            kind("cluster_role", rbac, "ClusterRole", false, rules),
            kind("cluster_role_binding", rbac, "ClusterRoleBinding", false, binding),
        ],
    }))
    .expect("the Kubernetes registration deserialises")
}

const KUBERNETES_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: aegis-platform-kubernetes }
spec:
  provider: kubernetes
  resources:
    - { id: worker-sa, kind: service_account, namespace: aegis, name: aegis-temporal-worker }
    - { id: trust, kind: config_map, namespace: aegis, name: aegis-platform-trust, data: { ca.pem: PEM } }
    - id: review
      kind: cluster_role_binding
      name: aegis-orchestrator-token-review
      role_ref: { kind: ClusterRole, name: "system:auth-delegator" }
      subjects: [{ kind: ServiceAccount, namespace: aegis, name: aegis-orchestrator }]
    - { id: old, kind: config_map, namespace: aegis, name: old, state: absent }
"#;

fn converges(check: bool) -> Vec<ToolConverge> {
    let m = ProviderStateManifest::parse(KUBERNETES_STATE, Some(&kubernetes())).expect("valid");
    m.calls(&kubernetes(), check)
        .into_iter()
        .map(|(id, call)| match call {
            ProviderCall::Converge(c) => c,
            other => panic!("{id}: expected a converge call, got {other:?}"),
        })
        .collect()
}

#[test]
fn a_shaped_kind_reads_and_deletes_with_its_fixed_arguments() {
    assert_eq!(kubernetes().problems(), Vec::<String>::new());
    let all = converges(true);
    let config_map = |name: &str| json!({ "apiVersion": "v1", "kind": "ConfigMap", "namespace": "aegis", "name": name });
    assert_eq!(all[1].identity, config_map("aegis-platform-trust"));
    // A cluster-scoped kind names no namespace.
    assert_eq!(
        all[2].identity,
        json!({ "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRoleBinding",
                "name": "aegis-orchestrator-token-review" })
    );
    assert_eq!(
        all[3].decide(Some(&json!({ "kind": "ConfigMap" }))),
        ToolStep::Delete(config_map("old"))
    );
}

#[test]
fn a_shaped_kind_writes_its_whole_object_as_one_argument() {
    let trust = &converges(false)[1];
    let ToolStep::Create(args) = trust.decide(None) else {
        panic!("expected a create")
    };
    assert_eq!(args.as_object().unwrap().len(), 1, "{args}");
    let manifest: Value = serde_json::from_str(args["resource"].as_str().unwrap()).unwrap();
    assert_eq!(
        manifest,
        json!({ "apiVersion": "v1", "kind": "ConfigMap",
                "metadata": { "name": "aegis-platform-trust", "namespace": "aegis" },
                "data": { "ca.pem": "PEM" } })
    );
}

#[test]
fn a_shaped_kind_compares_the_object_the_server_answers() {
    let all = converges(false);
    // As resources_get answers it: the object whole, with what Kubernetes adds.
    let mut have = json!({ "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": { "name": "aegis-platform-trust", "namespace": "aegis", "uid": "u", "resourceVersion": "9" },
        "data": { "ca.pem": "PEM" } });
    let read = |v: &Value| {
        all[1]
            .read_answer(&json!({ "content": [{ "type": "text", "text": "kind: ConfigMap" }], "structuredContent": v }))
            .unwrap()
    };
    assert_eq!(all[1].decide(read(&have).as_ref()), ToolStep::InPlace);
    have["data"]["ca.pem"] = json!("OLD");
    match all[1].decide(read(&have).as_ref()) {
        ToolStep::Update { args, fields } => {
            assert_eq!(fields, ["data"]);
            assert!(args["resource"].as_str().unwrap().contains("PEM"), "{args}");
        }
        other => panic!("expected an update, got {other:?}"),
    }
    let binding = json!({ "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRoleBinding",
        "metadata": { "name": "aegis-orchestrator-token-review", "uid": "u" },
        "roleRef": { "apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": "system:auth-delegator" },
        "subjects": [{ "kind": "ServiceAccount", "namespace": "aegis", "name": "aegis-orchestrator" }] });
    assert_eq!(all[2].decide(Some(&binding)), ToolStep::InPlace);
}

/// The server answers a missing object as an error whose structured content
/// is the API's status. Only the status the registration names is "absent".
#[test]
fn a_failed_read_is_absent_only_as_the_registration_says() {
    let trust = &converges(true)[1];
    let failed = |code: u16, text: &str| {
        json!({ "isError": true, "structuredContent": { "code": code, "reason": "R" },
                "content": [{ "type": "text", "text": text }] })
    };
    assert_eq!(trust.read_answer(&failed(404, "not found")), Ok(None));
    assert!(matches!(
        trust.read_answer(&failed(403, "forbidden")),
        Err(s) if s.contains("forbidden")
    ));
    let bare = json!({ "isError": true, "content": [{ "type": "text", "text": "not found" }] });
    assert!(trust.read_answer(&bare).is_err());
    // A kind that says nothing of absence keeps every error a failure.
    let m = ProviderStateManifest::parse(LABELS_STATE, Some(&labels())).unwrap();
    let ProviderCall::Converge(label) = &m.calls(&labels(), true)[0].1 else {
        panic!("expected a converge call")
    };
    assert!(label.read_answer(&failed(404, "not found")).is_err());
}

#[test]
fn a_field_a_shaped_kind_does_not_place_is_refused() {
    let state = KUBERNETES_STATE.replace("data: { ca.pem: PEM }", "binary_data: { x: eA== }");
    let p = ProviderStateManifest::parse(&state, Some(&kubernetes())).unwrap_err();
    assert!(
        p.iter().any(|x| x.contains("binary_data is not a field")),
        "{p:?}"
    );
}

#[test]
fn a_bad_shape_is_refused() {
    let with = |shape: Value| -> Vec<String> {
        serde_json::from_value::<ProviderRegistrationSpec>(json!({
            "name": "s", "server": "s",
            "kinds": [{ "kind": "x", "mode": "tools", "identity": ["name"],
                        "read": "get", "create": "put", "shape": shape }],
        }))
        .unwrap()
        .problems()
    };
    let object = json!({ "metadata": { "name": { "$field": "name" } } });
    for (shape, needle) in [
        (
            json!({ "args": { "name": "fixed" } }),
            "is an identity field",
        ),
        (json!({ "object": { "kind": "X" } }), "does not place name"),
        (json!({ "object": "text" }), "object must be"),
        (
            json!({ "object": { "n": { "$field": "name" }, "s": { "$field": "state" } } }),
            "places \"state\"",
        ),
        (json!({ "object_argument": "resource" }), "needs object"),
        (
            json!({ "object": object, "absent": {} }),
            "absent must name",
        ),
    ] {
        let p = with(shape);
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
    assert_eq!(with(json!({ "object": object })), Vec::<String>::new());
}

/// A read tool's answer: the object, or none. An error is never "absent",
/// so a failed read cannot become a create.
#[test]
fn a_read_answer_is_the_object_none_or_a_failure() {
    let obj = json!({ "name": "bug" });
    assert_eq!(read_object(&obj), Ok(Some(obj.clone())));
    assert_eq!(
        read_object(&json!({ "structuredContent": obj.clone(), "content": [] })),
        Ok(Some(obj.clone()))
    );
    assert_eq!(
        read_object(&json!({ "content": [{ "type": "text", "text": "{\"name\":\"bug\"}" }] })),
        Ok(Some(obj.clone()))
    );
    assert_eq!(
        read_object(&json!({ "content": [{ "type": "text", "text": "null" }] })),
        Ok(None)
    );
    assert_eq!(read_object(&json!({ "content": [] })), Ok(None));
    assert_eq!(read_object(&Value::Null), Ok(None));
    assert_eq!(read_object(&json!([])), Ok(None));
    assert_eq!(read_object(&json!([obj.clone()])), Ok(Some(obj.clone())));
    assert!(read_object(&json!([obj.clone(), obj.clone()])).is_err());
    let failed = read_object(
        &json!({ "isError": true, "content": [{ "type": "text", "text": "401 bad credentials" }] }),
    );
    assert!(
        matches!(&failed, Err(s) if s.contains("401 bad credentials")),
        "{failed:?}"
    );
}

#[tokio::test]
async fn a_workspace_sees_platform_registrations_and_only_its_own() {
    use crate::domain::shared_kernel::TenantId;
    let repo = InMemoryProviderRegistrationRepository::with_platform(vec![cloudflare()]);
    let a = TenantId::new("t-a").unwrap();
    let b = TenantId::new("t-b").unwrap();
    repo.upsert(&a, &labels(), "alice").await.unwrap();

    let names = |list: Vec<ProviderRegistration>| {
        list.into_iter()
            .map(|r| (r.spec.name.clone(), r.scope()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(repo.list(&a).await.unwrap()),
        vec![
            ("cloudflare".to_string(), "platform"),
            ("gh-labels".to_string(), "workspace")
        ]
    );
    assert_eq!(
        names(repo.list(&b).await.unwrap()),
        vec![("cloudflare".to_string(), "platform")]
    );
    assert!(repo.get(&b, "gh-labels").await.unwrap().is_none());
    assert!(repo.get(&b, "cloudflare").await.unwrap().is_some());
    assert!(!repo.remove(&b, "gh-labels").await.unwrap());
    assert!(!repo.remove(&a, "cloudflare").await.unwrap());
    assert!(repo.remove(&a, "gh-labels").await.unwrap());
}
