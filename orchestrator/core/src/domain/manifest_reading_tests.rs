// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a manifest of a declared state is refused with: the place and what
//! belongs there, and nothing the manifest holds.

use crate::domain::host_state::{manifest_from_tree, HostStateManifest};
use crate::domain::provider_registration::{ProviderRegistrationSpec, CLOUDFLARE_KINDS};
use crate::domain::provider_state::ProviderStateManifest;
use serde_json::json;

/// Made up, and in no sentence.
const HELD: &str = "held-1f9c";

const HOST: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata: { name: api }
spec:
  target: All
  vars: { port: "8080" }
  secrets: { db: "api/db#password" }
  resources:
    - { id: env, kind: file, path: /etc/api.env, content: "P=((vars.port)) D=((secret.db))" }
    - { id: svc, kind: service, name: api, watch: [env] }
"#;

const PROVIDER: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: example.com, type: CNAME, name: api.example.com, content: lb.example.com }
    - { id: tls, kind: zone_setting, zone: example.com, setting: ssl, value: strict }
"#;

fn cloudflare() -> ProviderRegistrationSpec {
    let kind = |kind: &str| json!({ "kind": kind, "mode": "code", "tool": "execute", "generator": "cloudflare" });
    serde_json::from_value(json!({
        "name": "cloudflare", "server": "cloudflare",
        "kinds": CLOUDFLARE_KINDS.iter().map(|k| kind(k)).collect::<Vec<_>>(),
    }))
    .unwrap()
}

/// `from` in `manifest` replaced, once, by `to`.
fn with(manifest: &str, from: &str, to: &str) -> String {
    assert_eq!(manifest.matches(from).count(), 1, "{from}");
    manifest.replace(from, to)
}

/// `problems` name `place` and hold nothing of the manifest's.
fn assert_told(problems: &[String], place: &str) {
    let all = problems.join("\n");
    assert!(all.contains(place), "missing {place:?} in:\n{all}");
    assert!(!all.contains(HELD), "a value of the manifest in:\n{all}");
}

#[test]
fn the_manifests_these_tests_change_are_valid() {
    HostStateManifest::parse(HOST).expect("the host state");
    ProviderStateManifest::parse(PROVIDER, Some(&cloudflare())).expect("the provider state");
}

#[test]
fn a_host_states_problems_name_the_place_and_no_value() {
    for (from, to, place) in [
        // In the place of its `path#field`.
        (
            "\"api/db#password\"",
            HELD,
            "spec.secrets: each value must be path#field",
        ),
        // Of the wrong type, beside and below the fields a state takes.
        (
            "secrets: { db: \"api/db#password\" }",
            "secrets: held-1f9c",
            "spec.secrets must be a map",
        ),
        (
            "{ port: \"8080\" }",
            "{ port: [held-1f9c] }",
            "spec.vars: each value must be text",
        ),
        (
            "metadata: { name: api }",
            "metadata: held-1f9c",
            "metadata must be a map of name",
        ),
        (
            "{ name: api }",
            "{ name: { held-1f9c: held-1f9c } }",
            "metadata.name must be text",
        ),
        (
            "target: All",
            "target: held-1f9c",
            "spec.target must be All",
        ),
        (
            "target: All",
            "target: { Selector: { tags: held-1f9c } }",
            "spec.target must be All",
        ),
        (
            "  target: All",
            "  continue_on_failure: held-1f9c\n  target: All",
            "spec.continue_on_failure must be true or false",
        ),
        // As a field's name.
        (
            "  target: All",
            "  held-1f9c: 1\n  target: All",
            "spec has a field it does not take",
        ),
        (
            "kind: HostState",
            "kind: HostState\nheld-1f9c: 1",
            "the manifest has a field it does not take",
        ),
        (
            "{ db: ",
            "{ held-1f9c: ",
            "spec.secrets: each name must be letters",
        ),
        (
            "{ port: ",
            "{ held-1f9c: ",
            "spec.vars: each name must be letters",
        ),
        // In a value a check reads.
        (
            "100monkeys.ai/v1",
            HELD,
            "apiVersion must be 100monkeys.ai/v1",
        ),
        (
            "kind: HostState",
            "kind: held-1f9c",
            "kind must be HostState",
        ),
        (
            "{ name: api }",
            "{ name: held-1f9c_ }",
            "metadata.name must be",
        ),
        (
            "kind: file",
            "kind: held-1f9c",
            "spec.resources[0]: kind must be one of",
        ),
        ("[env]", "[held-1f9c]", "spec.resources[1]: watches an id"),
        (
            "id: env,",
            "id: \"held-1f9c((x))\",",
            "spec.resources[0]: id holds a placeholder",
        ),
        (
            "((vars.port))",
            "((platform.held-1f9c))",
            "spec.resources[0] uses a ((platform.NAME))",
        ),
    ] {
        let manifest = with(HOST, from, to);
        let problems = HostStateManifest::parse(&manifest).expect_err(place);
        assert_told(&problems, place);
    }
}

#[test]
fn an_undeclared_name_is_told_by_its_resource() {
    let named = "held_1f9c";
    for (from, scope) in [("((vars.port))", "vars"), ("((secret.db))", "secret")] {
        let manifest = with(HOST, from, &format!("(({scope}.{named}))"));
        let problems = HostStateManifest::parse(&manifest).unwrap_err().join("\n");
        let place = format!("spec.resources[0] uses a (({scope}.NAME))");
        assert!(problems.contains(&place), "{problems}");
        assert!(!problems.contains(named), "{problems}");
    }
}

#[test]
fn an_entry_of_a_map_is_told_by_its_number() {
    let four = "secrets: { db: \"api/db#password\", c: held-1f9c, a: \"x/y#z\", d: held-1f9c }";
    let manifest = with(HOST, "secrets: { db: \"api/db#password\" }", four);
    let problems = HostStateManifest::parse(&manifest).unwrap_err();
    // By name: a, c, d, db.
    assert_told(
        &problems,
        "wrong: entry 2 and 3 of 4, counted in alphabetical order",
    );

    let vars = "vars: { port: \"8080\", b: 1, a: x }";
    let manifest = with(HOST, "vars: { port: \"8080\" }", vars);
    let problems = HostStateManifest::parse(&manifest).unwrap_err();
    assert_told(
        &problems,
        "wrong: entry 2 of 3, counted in alphabetical order",
    );
}

/// The values of one host each: the host and the name are told by number too.
#[test]
fn the_values_of_a_host_are_told_by_its_number() {
    const TWO: &str = "\"00000000-0000-0000-0000-000000000002\"";
    let state = |host: &str, own: &str| {
        let shared = "  vars: { port: \"8080\" }";
        let one = "\"00000000-0000-0000-0000-000000000001\": { member: one }";
        let both = format!("{shared}\n  host_vars:\n    {one}\n    {host}: {own}");
        HostStateManifest::parse(&with(HOST, shared, &both))
    };
    state(TWO, "{ member: two }").expect("values of two hosts");
    for (host, own, place) in [
        (
            HELD,
            "{ member: two }",
            "is named by an edge's node id (wrong: entry 2 of 2",
        ),
        (
            TWO,
            "{ held-1f9c: two }",
            "spec.host_vars: each name must be letters",
        ),
        (
            TWO,
            "{ held-1f9c: two }",
            "spec.host_vars: every host must have the same names",
        ),
        (
            TWO,
            "{ port: held-1f9c }",
            "spec.host_vars: a name is also in spec.vars",
        ),
        (
            TWO,
            "{ member: \"held-1f9c((x\" }",
            "spec.host_vars: each value must be a plain value",
        ),
        (
            TWO,
            "{ member: [held-1f9c] }",
            "spec.host_vars must be a map of node ids",
        ),
        (TWO, HELD, "spec.host_vars must be a map of node ids"),
    ] {
        assert_told(&state(host, own).expect_err(place), place);
    }
}

#[test]
fn a_certificates_problems_name_no_value() {
    let manifest = with(
        HOST,
        "- { id: svc, kind: service, name: api, watch: [env] }",
        "- { id: env, kind: certificate, pki: held-1f9c, role_id: held-1f9c, container_uid: held-1f9c }",
    );
    let problems = HostStateManifest::parse(&manifest).unwrap_err();
    for place in [
        "duplicate id, which spec.resources[0] has too",
        "pki must be <mount>/issue/<role>",
        "role_id must be one ((secret.NAME))",
        "container_uid must be a uid",
    ] {
        assert_told(&problems, place);
    }
}

#[test]
fn a_provider_states_problems_name_the_place_and_no_value() {
    let registration = cloudflare();
    for (from, to, place) in [
        (
            "metadata: { name: dns }",
            "metadata: held-1f9c",
            "metadata must be a map of name",
        ),
        (
            "{ name: dns }",
            "{ name: [held-1f9c] }",
            "metadata.name must be text",
        ),
        (
            "{ name: dns }",
            "{ name: held-1f9c_ }",
            "metadata.name must be",
        ),
        (
            "provider: cloudflare",
            "provider: held-1f9c",
            "spec.provider must name a provider",
        ),
        (
            "provider: cloudflare",
            "provider: { a: held-1f9c }",
            "spec.provider must be text",
        ),
        (
            "provider: cloudflare",
            "provider: cloudflare\n  account_id: held-1f9c",
            "spec.account_id must be",
        ),
        (
            "kind: ProviderState",
            "kind: held-1f9c",
            "kind must be ProviderState",
        ),
        (
            "kind: dns_record",
            "kind: held-1f9c",
            "spec.resources[0]: kind must be one of",
        ),
        ("type: CNAME", "type: held-1f9c", "type must be one of"),
        (
            "name: api.example.com",
            "name: held-1f9c",
            "name must be in its zone",
        ),
        (
            "name: api.example.com",
            "name: held-1f9c/",
            "name must be a domain name",
        ),
        (
            "setting: ssl",
            "setting: held-1f9c",
            "setting must be one of",
        ),
        (
            "value: strict",
            "value: held-1f9c",
            "value of ssl must be one of",
        ),
        (
            "id: tls, kind: zone_setting",
            "id: tls, kind: worker_route, pattern: held-1f9c",
            "pattern must be",
        ),
        (
            "id: tls, kind: zone_setting",
            "id: tls, kind: pages_project, name: held-1f9c_",
            "name must be a Pages project's name",
        ),
        (
            "lb.example.com",
            "\"((platform.held-1f9c))\"",
            "spec.resources[0] uses a ((platform.NAME))",
        ),
    ] {
        let manifest = with(PROVIDER, from, to);
        let problems =
            ProviderStateManifest::parse(&manifest, Some(&registration)).expect_err(place);
        assert_told(&problems, place);
    }
}

#[test]
fn each_cloudflare_kind_tells_the_place_and_no_value() {
    let registration = cloudflare();
    let account = "provider: cloudflare\n  account_id: 0123456789abcdef0123456789abcdef";
    let manifest = with(PROVIDER, "provider: cloudflare", account);
    let last = "id: tls, kind: zone_setting, zone: example.com, setting: ssl, value: strict";
    for (fields, place) in [
        (
            "kind: d1_database, name: held-1f9c!",
            "name must be a D1 database's name",
        ),
        (
            "kind: d1_database, name: game, held-1f9c: 1",
            "takes only name and primary_location_hint",
        ),
        (
            "kind: r2_bucket, name: held-1f9c_",
            "name must be an R2 bucket's name",
        ),
        (
            "kind: r2_bucket_lifecycle, bucket: held-1f9c_, delete_after_days: {}",
            "bucket must be an R2 bucket's name",
        ),
        (
            "kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: {}, held-1f9c: 1",
            "takes only bucket and delete_after_days",
        ),
        (
            "kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { gone/: 30, held-1f9c: 30 }",
            "delete_after_days: each prefix must be a folder",
        ),
        (
            "kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { gone/: 30, held-1f9c/: 0 }",
            "from 1 to 3650 (wrong: entry 2 of 2",
        ),
        (
            "kind: r2_bucket_lock, bucket: held-1f9c_, keep_days: 1",
            "bucket must be an R2 bucket's name",
        ),
        (
            "kind: r2_bucket_lock, bucket: copies, keep_days: 1, held-1f9c: 1",
            "takes only bucket and keep_days",
        ),
        (
            "kind: container_application, name: held-1f9c!, max_instances: 1",
            "name must be a container application's name",
        ),
        (
            "kind: container_application, name: app, max_instances: 1, held-1f9c: 1",
            "takes only name and max_instances",
        ),
        (
            "kind: kv_namespace, title: held-1f9c!",
            "title must be a KV namespace's title",
        ),
        (
            "kind: kv_entry, namespace: app, key: \"held-1f9c \", value: a",
            "key must be",
        ),
        (
            "kind: kv_entry, namespace: app, key: a, value: a, held-1f9c: 1",
            "takes only namespace, key and value",
        ),
        (
            "kind: spectrum_application, zone: example.com, name: held-1f9c, protocol: tcp/22, script: a",
            "name must be in its zone",
        ),
        (
            "kind: spectrum_application, zone: example.com, name: example.com, protocol: held-1f9c",
            "protocol must be one TCP or UDP port",
        ),
        (
            "kind: worker_domain, zone: example.com, hostname: held-1f9c, service: a",
            "hostname must be in its zone",
        ),
        (
            "kind: worker_domain, zone: example.com, hostname: example.com, service: held-1f9c!",
            "service must be a Worker's name",
        ),
        (
            "kind: pages_domain, project: held-1f9c_, name: example.com",
            "project must be a Pages project's name",
        ),
        (
            "kind: lb_pool, name: a, origins: [{ name: b }], monitor: held-1f9c",
            "monitor must be the id of a lb_monitor",
        ),
        (
            "kind: load_balancer, zone: example.com, name: example.com, default_pools: [held-1f9c]",
            "default_pools must be the id of a lb_pool",
        ),
        (
            "kind: notification_policy, name: a, alert_type: load_balancing_health_alert, filters: { held-1f9c: 1 }",
            "event_source, and no other field",
        ),
        (
            "kind: notification_policy, name: a, alert_type: load_balancing_health_alert, filters: { pools: [held-1f9c] }",
            "filters.pools must be the id of a lb_pool",
        ),
    ] {
        let manifest = with(&manifest, last, &format!("id: last, {fields}"));
        let problems =
            ProviderStateManifest::parse(&manifest, Some(&registration)).expect_err(place);
        assert_told(&problems, place);
    }
}

#[test]
fn a_text_that_is_no_yaml_is_told_by_its_line() {
    for held in [
        "kind: HostState\nspec: { a: held-1f9c",
        "kind: HostState\nspec: *held-1f9c",
        "kind: HostState\nspec: \"held-1f9c",
    ] {
        let host = HostStateManifest::parse(held).unwrap_err();
        assert_told(&host, "cannot be read as YAML, at line ");
        let provider = ProviderStateManifest::parse(held, None).unwrap_err();
        assert_eq!(host, provider);
    }
    // A text that is one value and no map.
    let one = HostStateManifest::parse(HELD).unwrap_err();
    assert_told(
        &one,
        "the manifest must be a map of apiVersion, kind, metadata, spec",
    );
}

#[test]
fn every_problem_of_a_shape_is_told_at_once() {
    let problems = HostStateManifest::parse("kind: 1\nspec: { resources: held-1f9c }").unwrap_err();
    for place in [
        "apiVersion is missing",
        "kind must be text",
        "metadata is missing",
        "spec.target is missing",
        "spec.resources must be a list",
    ] {
        assert_told(&problems, place);
    }
}

#[test]
fn a_file_of_a_runs_tree_is_told_the_same_way() {
    let none = std::collections::BTreeMap::new();
    let manifest = with(HOST, "{ name: api }", "{ name: held-1f9c }");
    let told = manifest_from_tree("api", "host-states/api.yaml", manifest.as_bytes(), &none);
    let told = told.unwrap_err();
    assert!(told.contains("metadata.name must be \"api\""), "{told}");
    assert!(!told.contains(HELD), "{told}");
}
