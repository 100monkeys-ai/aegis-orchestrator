// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider registrations (AEGIS ADR-157 D11, the Update of 2026-12-07): a
//! provider is a registration naming an MCP server and its resource kinds,
//! not code. A `ProviderState` is valid only against the registration its
//! `spec.provider` names, and its plan and apply resolve each kind through
//! that registration.

use super::*;
use crate::domain::provider_api::{ApiAnswer, ApiDescription, ApiOperation, ApiOwner};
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
        "name must be 1-63",
        "server",
        "kinds[0]: generator must be one of cloudflare",
        "kinds[1]: cloudflare does not generate this kind; it generates dns_record,",
        "kinds[2]: kind is an earlier entry's",
        "identity",
        "kinds[2]: the read tool must be",
        "kinds[2]: the create tool must be",
        "kinds[3]: kind must be lowercase",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
    // Each names the place, and none what stands there.
    for held in [
        "Bad Name",
        "route53",
        "waf_rule",
        "github.create",
        "Bad-Kind",
    ] {
        assert!(!p.iter().any(|x| x.contains(held)), "{held}: {p:?}");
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
            .any(|x| x.contains("must name a provider registered in this workspace")),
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
            .any(|x| x.contains("kind must be one of label, milestone")),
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
    assert!(
        p.iter().any(|x| x.contains("[0]: kind must be one of")),
        "{p:?}"
    );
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
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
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
    assert_eq!(bug.create.as_deref(), Some("create_label"));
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

/// A report names each declared field that differs, down to the field inside
/// an object, and no value: a plan is approved by nobody, and what an object
/// has now may be private.
#[test]
fn what_differs_in_an_object_is_named_and_no_value_told() {
    let m = ProviderStateManifest::parse(LABELS_STATE, Some(&labels())).unwrap();
    let calls = m.calls(&labels(), true);
    let ProviderCall::Converge(bug) = &calls[0].1 else {
        panic!("expected a converge call")
    };
    let converge = ToolConverge {
        identity: json!({}),
        declared: json!({
            "color": "red",
            "same": 1,
            "data": { "port": "81", "db_password": "new-one", "ca": "-----BEGIN PRIVATE KEY-----" },
            "header": { "Host": ["a.example"] },
        }),
        ..bug.clone()
    };
    let have = json!({
        "color": "blue", "same": 1, "added_by_the_provider": "kept back",
        "data": { "port": "80", "db_password": "old-one", "ca": "none", "extra": "kept back" },
        "header": { "Host": ["old-host"] },
    });
    let found = converge.found(Some(&have));
    let mut names: Vec<&str> = found
        .changes
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "color",
            "data.ca",
            "data.db_password",
            "data.port",
            "header.Host"
        ]
    );
    assert_eq!(
        found.changes[0],
        json!({ "what": "field", "name": "color", "change": "changed" })
    );
    assert_eq!(found.equal, ["same"]);
    let told = json!(found.changes).to_string();
    for kept in [
        "kept back",
        "old-",
        "new-one",
        "PRIVATE",
        "blue",
        "red",
        "80",
    ] {
        assert!(!told.contains(kept), "{told}");
    }
    let added = converge.found(None);
    assert_eq!(
        added.changes,
        [json!({ "what": "object", "change": "added" })]
    );
}

/// The provider's generated code answers the fields that differ; what is told
/// of them is decided here.
#[test]
fn a_code_kinds_answer_is_told_the_same_way() {
    let found = Found::answered(&json!({
        "status": "changed", "diff": "would set content",
        "differs": [
            { "name": "content", "from": "a", "to": "b" },
            { "name": "api_token", "from": "old", "to": "new" },
            { "name": "bindings" },
        ],
        "equal": ["ttl"],
    }));
    assert_eq!(
        found.changes,
        [
            json!({ "what": "field", "name": "content", "change": "changed", "from": "a", "to": "b" }),
            json!({ "what": "field", "name": "api_token", "change": "changed", "secret": true }),
            json!({ "what": "field", "name": "bindings", "change": "changed" }),
        ]
    );
    assert_eq!(found.equal, ["ttl"]);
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
        p.iter()
            .any(|x| x.contains("a field its kind does not take")),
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

const API: &str = "5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5b";

/// A platform registration of an API that names its objects in the path.
fn hosting() -> Value {
    json!({
        "name": "hosting", "connection": "hosting",
        "kinds": [{
            "kind": "site", "mode": "tools", "api": API,
            "identity": ["owner", "site"], "required": ["plan"],
            "read": "sites/get", "create": "sites/create",
            "update": "sites/update", "delete": "sites/delete",
            "shape": {
                "object": {
                    "slug": { "$field": "site" }, "plan": { "$field": "plan" },
                    "limits": { "cpu": { "$field": "cpu" } }, "labels": { "$field": "labels" },
                },
                "absent": { "status": 404 },
            },
        }],
    })
}

fn registration_of(value: Value) -> ProviderRegistrationSpec {
    serde_json::from_value(value).expect("a registration")
}

/// A registration whose calls carry an App's connection names the rights of
/// its tokens: reading ones for a plan, and those of an apply.
#[test]
fn an_apps_registration_names_the_rights_of_its_tokens() {
    let registration = |connection: &str, rights: Value| {
        let mut value = json!({
            "name": "hosting", "connection": connection,
            "kinds": [{
                "kind": "site", "mode": "tools",
                "api": "5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5b",
                "identity": ["owner"], "read": "sites/get",
            }],
        });
        if connection == "github-app" {
            value["kinds"][0]["no_repository"] = json!(true);
        }
        if !rights.is_null() {
            value["rights"] = rights;
        }
        registration_of(value)
    };
    let fine = json!({
        "read": { "pages": "read" },
        "write": { "pages": "write", "metadata": "read" },
    });
    let good = registration("github-app", fine.clone());
    assert_eq!(good.problems(), Vec::<String>::new());
    for (rights, why) in [
        (Value::Null, "needs rights"),
        (json!({ "write": { "pages": "write" } }), "rights.read"),
        (json!({ "read": { "pages": "read" } }), "rights.write"),
        (
            json!({ "read": { "pages": "write" }, "write": { "pages": "write" } }),
            "only read",
        ),
        (
            json!({ "read": { "pages": "read" }, "write": { "pages": "admin" } }),
            "admin",
        ),
        // An apply reads too, with its own token.
        (
            json!({ "read": { "pages": "read" }, "write": { "metadata": "read" } }),
            "pages",
        ),
    ] {
        let problems = registration("github-app", rights).problems();
        assert!(
            problems.iter().any(|problem| problem.contains(why)),
            "{why}: {problems:?}"
        );
    }
    let others = registration("hosting", fine).problems();
    assert!(
        others.iter().any(|problem| problem.contains("github-app")),
        "{others:?}"
    );

    // A yes to an apply is to these rights.
    let covered = |registration: &ProviderRegistrationSpec| {
        ApiKind::of(registration, &registration.kinds[0])
            .unwrap()
            .covered()
    };
    let more = registration(
        "github-app",
        json!({ "read": { "pages": "read" }, "write": { "pages": "write", "secrets": "write" } }),
    );
    assert_ne!(covered(&good), covered(&more));
}

/// A token of an App is for the one repository an object stands in, so a kind
/// says which field names it, or that there is none.
#[test]
fn an_apps_kind_says_which_field_names_its_repository_or_that_none_does() {
    let problems = |connection: &str, said: Value| {
        let mut value = hosting();
        value["connection"] = json!(connection);
        if connection == "github-app" {
            value["rights"] = json!({
                "read": { "pages": "read" }, "write": { "pages": "write" },
            });
        }
        let kind = value["kinds"][0].as_object_mut().unwrap();
        kind.extend(said.as_object().unwrap().clone());
        registration_of(value).problems()
    };
    for said in [
        json!({ "repository": "site", "repository_owner": "owner" }),
        json!({ "no_repository": true }),
    ] {
        assert_eq!(problems("github-app", said), Vec::<String>::new());
    }
    for (connection, said) in [
        ("github-app", json!({})),
        ("github-app", json!({ "no_repository": false })),
        // A name alone may be that of another account's.
        ("github-app", json!({ "repository": "site" })),
        ("github-app", json!({ "repository_owner": "owner" })),
        (
            "github-app",
            json!({ "repository": "plan", "repository_owner": "owner" }),
        ),
        (
            "github-app",
            json!({ "repository": "site", "repository_owner": "plan" }),
        ),
        (
            "github-app",
            json!({ "repository": "site", "repository_owner": "site" }),
        ),
        (
            "github-app",
            json!({ "repository": "site", "repository_owner": "owner", "no_repository": true }),
        ),
        ("hosting", json!({ "repository": "site" })),
        ("hosting", json!({ "repository_owner": "owner" })),
        ("hosting", json!({ "no_repository": true })),
    ] {
        let found = problems(connection, said.clone());
        assert_eq!(found.len(), 1, "{connection} {said}: {found:?}");
        assert!(found[0].contains("repository"), "{said}: {found:?}");
    }
}

/// The operations of that API, as the gateway describes them.
fn hosting_api() -> ApiDescription {
    let operation = |id: &str, method: &str, path: &[&str]| ApiOperation {
        id: id.into(),
        method: method.into(),
        path_parameters: path.iter().map(|p| p.to_string()).collect(),
    };
    ApiDescription {
        provider: Some("hosting".into()),
        operations: vec![
            operation("sites/get", "GET", &["owner", "site"]),
            operation("sites/create", "POST", &["owner"]),
            operation("sites/update", "PATCH", &["owner", "site"]),
            operation("sites/delete", "DELETE", &["owner", "site"]),
        ],
    }
}

fn site(fields: &str) -> String {
    format!("apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: {{ name: sites }}\nspec:\n  provider: hosting\n  resources:\n    - {{ id: web, kind: site, owner: acme, site: web{fields} }}\n")
}

fn site_converge(registration: &ProviderRegistrationSpec, fields: &str) -> ToolConverge {
    let state = ProviderStateManifest::parse(&site(fields), Some(registration)).expect("valid");
    match state.calls(registration, true).remove(0).1 {
        ProviderCall::Converge(converge) => converge,
        other => panic!("expected a converge call, got {other:?}"),
    }
}

#[test]
fn a_kind_of_an_api_names_its_operations_and_no_server() {
    assert_eq!(registration_of(hosting()).problems(), Vec::<String>::new());
    for (at, value, needle) in [
        ("/kinds/0/api", Value::Null, "server"),
        ("/kinds/0/read", json!("sites get"), "operation"),
        (
            "/kinds/0/shape/object_argument",
            json!("body"),
            "object_argument",
        ),
        ("/kinds/0/shape/absent", json!({ "code": 404 }), "absent"),
        ("/kinds/0/shape/absent", json!({ "status": 403 }), "absent"),
        ("/kinds/0/required", json!(["colour"]), "colour"),
        ("/kinds/0/slash", json!(["plan"]), "slash"),
        ("/connection", json!("Not A Name"), "connection"),
    ] {
        let mut bad = hosting();
        let (parent, key) = at.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[key] = value;
        let problems = registration_of(bad).problems();
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "{at}: {problems:?}"
        );
    }
}

#[test]
fn only_a_platform_registration_names_a_connection_and_it_must() {
    let named = registration_of(hosting());
    assert_eq!(
        named.owner_problems(ApiOwner::Platform),
        Vec::<String>::new()
    );
    assert!(named.owner_problems(ApiOwner::Workspace)[0].contains("connection"));
    let mut without = hosting();
    without.as_object_mut().unwrap().remove("connection");
    let without = registration_of(without);
    assert_eq!(
        without.owner_problems(ApiOwner::Workspace),
        Vec::<String>::new()
    );
    assert!(without.owner_problems(ApiOwner::Platform)[0].contains("connection"));
}

#[test]
fn a_kinds_operations_are_checked_against_its_api() {
    let problems = |registration: Value, api: &ApiDescription| {
        registration_of(registration).kinds[0].operation_problems(api)
    };
    assert_eq!(problems(hosting(), &hosting_api()), Vec::<String>::new());
    for (role, operation, needle) in [
        ("read", "sites/list", "no operation"),
        ("read", "sites/create", "only reads"),
        ("delete", "sites/get", "writes nothing"),
    ] {
        let mut bad = hosting();
        bad["kinds"][0][role] = json!(operation);
        let p = problems(bad, &hosting_api());
        assert!(p.iter().any(|x| x.contains(needle)), "{role}: {p:?}");
    }
    // A path value nothing gives.
    let mut api = hosting_api();
    api.operations[0].path_parameters.push("region".into());
    let p = problems(hosting(), &api);
    assert!(p.iter().any(|x| x.contains("region")), "{p:?}");
    // A name that neither the object nor the path carries.
    let mut api = hosting_api();
    api.operations[1].path_parameters.clear();
    let p = problems(hosting(), &api);
    assert!(p.iter().any(|x| x.contains("owner")), "{p:?}");
}

/// An App's token is for the repository the state names, so every call has to
/// be to that one.
#[test]
fn every_operation_of_a_repositorys_kind_takes_its_owner_and_its_name() {
    let mut registration = hosting();
    let kind = registration["kinds"][0].as_object_mut().unwrap();
    kind.insert("repository".into(), json!("site"));
    kind.insert("repository_owner".into(), json!("owner"));
    kind.insert(
        "sets".into(),
        json!([{
            "field": "teams", "read": "teams/list", "by": "name", "id": "id",
            "resolve": { "operation": "teams/get", "args": {
                "owner": { "$field": "owner" }, "site": { "$field": "site" }, "team": { "$entry": true },
            } },
            "write": "teams/set", "argument": "team_ids",
        }]),
    );
    let problems = |registration: &Value, api: &ApiDescription| {
        registration_of(registration.clone()).kinds[0].operation_problems(api)
    };
    let mut api = hosting_api();
    api.operations[1].path_parameters.push("site".into());
    for (id, method, path) in [
        ("teams/list", "GET", &["owner", "site"][..]),
        ("teams/get", "GET", &["owner", "site", "team"][..]),
        ("teams/set", "PUT", &["owner", "site"][..]),
    ] {
        api.operations.push(ApiOperation {
            id: id.into(),
            method: method.into(),
            path_parameters: path.iter().map(|name| name.to_string()).collect(),
        });
    }
    assert_eq!(problems(&registration, &api), Vec::<String>::new());
    for (at, operation) in api.operations.iter().enumerate() {
        for field in ["owner", "site"] {
            let mut other = api.clone();
            other.operations[at]
                .path_parameters
                .retain(|name| name != field);
            let p = problems(&registration, &other);
            let told = |x: &String| {
                x.contains(&operation.id) && x.contains(field) && x.contains("its token")
            };
            assert!(p.iter().any(told), "{} {field}: {p:?}", operation.id);
        }
    }
    // A path that takes another value under the field's name.
    registration["kinds"][0]["sets"][0]["resolve"]["args"]["site"] = json!({ "$entry": true });
    let p = problems(&registration, &api);
    assert!(
        p.iter()
            .any(|x| x.contains("teams/get") && x.contains("site")),
        "{p:?}"
    );
}

#[test]
fn a_state_declares_what_its_kind_requires() {
    let registration = registration_of(hosting());
    let p = ProviderStateManifest::parse(&site(""), Some(&registration)).unwrap_err();
    assert!(p.iter().any(|x| x.contains("needs plan")), "{p:?}");
    // One to be removed is only named.
    let absent = site(", state: absent");
    assert!(ProviderStateManifest::parse(&absent, Some(&registration)).is_ok());
}

#[test]
fn an_object_left_empty_is_not_sent_and_a_declared_empty_list_is() {
    let registration = registration_of(hosting());
    let converge = site_converge(&registration, ", plan: small, labels: []");
    assert_eq!(
        converge.declared,
        json!({ "slug": "web", "plan": "small", "labels": [] })
    );
    let converge = site_converge(&registration, ", plan: small, cpu: 2");
    assert_eq!(
        converge.declared,
        json!({ "slug": "web", "plan": "small", "limits": { "cpu": 2 } })
    );
}

#[test]
fn an_operation_is_given_its_paths_values_beside_the_object() {
    let api = hosting_api();
    let converge = site_converge(&registration_of(hosting()), ", plan: small");
    let create = api.operation("sites/create").unwrap();
    assert_eq!(
        converge.operation_args(create, converge.declared.clone()),
        Ok(json!({ "slug": "web", "plan": "small", "owner": "acme" }))
    );
    let refused = converge.operation_args(create, json!({ "owner": "other" }));
    assert!(refused.unwrap_err().contains("owner"));
}

/// What names the object in the address is no field of it, so an answer
/// without it is no difference.
#[test]
fn what_the_path_names_is_not_compared() {
    let mut plain = hosting();
    plain["kinds"][0].as_object_mut().unwrap().remove("shape");
    let mut converge = site_converge(&registration_of(plain), ", plan: small");
    let have = json!({ "id": 7, "plan": "small" });
    assert!(matches!(
        converge.decide(Some(&have)),
        ToolStep::Update { .. }
    ));
    converge.found_by(hosting_api().operation("sites/get").unwrap());
    assert_eq!(converge.decide(Some(&have)), ToolStep::InPlace);
    assert!(matches!(
        converge.decide(Some(&json!({ "plan": "large" }))),
        ToolStep::Update { fields, .. } if fields == ["plan"]
    ));
}

#[test]
fn only_a_declared_404_is_absent_and_only_a_200_is_a_read() {
    let converge = site_converge(&registration_of(hosting()), ", plan: small");
    let mut undeclared = converge.clone();
    undeclared.absent = None;
    let answer = |status: u32, body: Option<Value>| ApiAnswer {
        status,
        body,
        message: "the provider's words".into(),
    };
    let object = json!({ "slug": "web" });
    assert_eq!(
        converge.read_api_answer(&answer(200, Some(object.clone()))),
        Ok(Some(object.clone()))
    );
    assert_eq!(converge.read_api_answer(&answer(404, None)), Ok(None));
    assert!(undeclared.read_api_answer(&answer(404, None)).is_err());
    for status in [201, 204, 206, 301, 401, 403, 429, 500] {
        let read = converge.read_api_answer(&answer(status, Some(object.clone())));
        assert!(
            read.as_ref().unwrap_err().contains(&status.to_string()),
            "{status}: {read:?}"
        );
    }
    for body in [None, Some(json!({})), Some(json!([])), Some(json!("x"))] {
        assert!(converge.read_api_answer(&answer(200, body)).is_err());
    }
    assert!(answer(204, None).wrote());
    assert!(!answer(302, None).wrote());
    let long = ApiAnswer {
        message: format!("a\nb{}", "x".repeat(900)),
        ..answer(403, None)
    };
    let said = long.refusal();
    assert!(said.contains("403") && !said.contains('\n'), "{said}");
    assert!(said.chars().count() < 400, "{said}");
}

#[test]
fn every_rule_of_a_kind_of_an_api_is_in_the_digest_of_its_calls() {
    let digest = |registration: Value| {
        let registration = registration_of(registration);
        let converge = site_converge(&registration, ", plan: small");
        calls_sha256(
            &registration.server,
            &[("web".into(), ProviderCall::Converge(converge))],
        )
    };
    let now = digest(hosting());
    assert_eq!(now, digest(hosting()));
    for (at, value) in [
        ("/connection", json!("other")),
        (
            "/kinds/0/api",
            json!("5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5c"),
        ),
        ("/kinds/0/update", json!("sites/replace")),
        ("/kinds/0/required", json!([])),
        ("/kinds/0/slash", json!(["site"])),
        ("/kinds/0/shape/absent", Value::Null),
    ] {
        let mut changed = hosting();
        *changed.pointer_mut(at).unwrap_or(&mut Value::Null) = value.clone();
        if at.ends_with("slash") {
            changed["kinds"][0]["slash"] = value;
        }
        assert_ne!(now, digest(changed), "{at}");
    }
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
