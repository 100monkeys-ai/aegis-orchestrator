// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `cloudflare` generator's Workers and Pages kinds (AEGIS ADR-157 D11):
//! a Worker's route, its custom domain and its script settings, a Pages
//! project and a Pages project's custom domain, and a Spectrum application
//! whose origin is a Worker, each one call of
//! `cloudflare.execute` whose code reads the object, compares the declared
//! fields and, when applying, writes only the difference.

use serde_json::{json, Value};

use super::*;
use crate::domain::provider_registration::{ProviderCall, CLOUDFLARE_KINDS};

fn cloudflare() -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "cloudflare",
        "server": "cloudflare",
        "kinds": CLOUDFLARE_KINDS
            .iter()
            .map(|k| json!({ "kind": k, "mode": "code", "tool": "execute", "generator": "cloudflare" }))
            .collect::<Vec<_>>(),
    }))
    .unwrap()
}

fn parse(yaml: &str) -> Result<ProviderStateManifest, Vec<String>> {
    ProviderStateManifest::parse(yaml, Some(&cloudflare()))
}

/// The `want` literal of each resource's generated code, by id.
fn wants(m: &ProviderStateManifest, check: bool) -> Vec<(String, Value)> {
    m.calls(&cloudflare(), check)
        .into_iter()
        .map(|(id, call)| match call {
            ProviderCall::Execute { tool, args } => {
                assert_eq!(tool, "execute");
                let code = args["code"].as_str().unwrap().to_string();
                let literal = code
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("const want = "))
                    .unwrap_or_else(|| panic!("no want literal in {code}"))
                    .trim_end_matches(';')
                    .to_string();
                (
                    id,
                    serde_json::from_str(&literal).expect("one JSON literal"),
                )
            }
            other => panic!("expected an execute call, got {other:?}"),
        })
        .collect()
}

const WORKERS_AND_PAGES: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: platform-web }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: ask, kind: worker_route, zone: myzaru.com, pattern: "ask.myzaru.com/*", script: zaru-web-production }
    - { id: ask-domain, kind: worker_domain, zone: myzaru.com, hostname: ask2.myzaru.com, service: zaru-web-production }
    - { id: web-settings, kind: worker_settings, script: zaru-web-production, observability: { enabled: true } }
    - { id: marketing, kind: pages_project, name: zaru-marketing, production_branch: main }
    - { id: marketing-apex, kind: pages_domain, project: zaru-marketing, name: myzaru.com }
"#;

#[test]
fn the_cloudflare_generator_writes_workers_and_pages_kinds() {
    for kind in [
        "worker_route",
        "worker_domain",
        "worker_settings",
        "pages_project",
        "pages_domain",
    ] {
        assert!(
            CLOUDFLARE_KINDS.contains(&kind),
            "{kind} is not a cloudflare kind"
        );
    }
    assert_eq!(cloudflare().problems(), Vec::<String>::new());
}

#[test]
fn a_worker_route_is_found_by_its_pattern_in_its_zone() {
    let m = parse(WORKERS_AND_PAGES).expect("valid");
    let w = &wants(&m, true)[0];
    assert_eq!(w.0, "ask");
    let w = &w.1;
    assert_eq!(w["scope"], "zone");
    assert_eq!(w["zone"], "myzaru.com");
    assert_eq!(w["list"], "workers/routes");
    assert_eq!(w["key"], json!({ "pattern": "ask.myzaru.com/*" }));
    assert_eq!(
        w["body"],
        json!({ "pattern": "ask.myzaru.com/*", "script": "zaru-web-production" })
    );
    assert_eq!(w["create"], json!({ "method": "POST", "path": "" }));
    assert_eq!(w["update"], json!({ "method": "PUT", "path": "/{id}" }));
    assert_eq!(w["delete"], "/{id}");
    assert_eq!(w["check"], true);
}

#[test]
fn a_worker_domain_is_attached_to_its_service_in_the_account() {
    let m = parse(WORKERS_AND_PAGES).expect("valid");
    let w = &wants(&m, false)[1].1;
    assert_eq!(w["scope"], "account");
    assert_eq!(w["account"], "7a1b2c3d4e5f60718293a4b5c6d7e8f9");
    assert_eq!(w["list"], "workers/domains");
    assert_eq!(w["key"], json!({ "hostname": "ask2.myzaru.com" }));
    assert_eq!(
        w["body"],
        json!({ "hostname": "ask2.myzaru.com", "service": "zaru-web-production",
                "environment": "production", "zone_name": "myzaru.com" })
    );
    // Attaching is one PUT of the collection, for a new domain and a change.
    assert_eq!(w["create"], json!({ "method": "PUT", "path": "" }));
    assert_eq!(w["update"], json!({ "method": "PUT", "path": "" }));
    assert_eq!(w["check"], false);
}

#[test]
fn a_worker_s_settings_are_patched_never_created_or_deleted() {
    let m = parse(WORKERS_AND_PAGES).expect("valid");
    let w = &wants(&m, true)[2].1;
    assert_eq!(w["single"], true);
    assert_eq!(
        w["list"],
        "workers/scripts/zaru-web-production/script-settings"
    );
    assert_eq!(w["body"], json!({ "observability": { "enabled": true } }));
    assert_eq!(w["create"], Value::Null);
    assert_eq!(w["delete"], Value::Null);
    assert_eq!(w["update"], json!({ "method": "PATCH", "path": "" }));
}

#[test]
fn a_pages_project_and_its_domain_are_found_by_name() {
    let m = parse(WORKERS_AND_PAGES).expect("valid");
    let all = wants(&m, true);
    let project = &all[3].1;
    assert_eq!(project["list"], "pages/projects");
    assert_eq!(project["key"], json!({ "name": "zaru-marketing" }));
    assert_eq!(project["id_field"], "name");
    assert_eq!(
        project["body"],
        json!({ "name": "zaru-marketing", "production_branch": "main" })
    );
    assert_eq!(project["create"], json!({ "method": "POST", "path": "" }));
    assert_eq!(
        project["update"],
        json!({ "method": "PATCH", "path": "/{id}" })
    );
    assert_eq!(project["delete"], "/{id}");

    let domain = &all[4].1;
    assert_eq!(domain["list"], "pages/projects/zaru-marketing/domains");
    assert_eq!(domain["key"], json!({ "name": "myzaru.com" }));
    assert_eq!(domain["body"], json!({ "name": "myzaru.com" }));
    assert_eq!(domain["id_field"], "name");
    // A domain has nothing to update: it is there or it is not.
    assert_eq!(domain["update"], Value::Null);
    assert_eq!(domain["delete"], "/{id}");
}

const SPECTRUM: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: platform-spectrum }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: ssh, kind: spectrum_application, zone: carbonforge.dev, name: ssh.carbonforge.dev, protocol: tcp/22, script: nuclear-notes-production }
"#;

#[test]
fn a_spectrum_application_sends_its_port_to_a_worker_named_by_its_script() {
    assert!(CLOUDFLARE_KINDS.contains(&"spectrum_application"));
    let m = parse(SPECTRUM).expect("valid");
    let w = &wants(&m, true)[0].1;
    assert_eq!(w["scope"], "zone");
    assert_eq!(w["zone"], "carbonforge.dev");
    assert_eq!(w["account"], "7a1b2c3d4e5f60718293a4b5c6d7e8f9");
    assert_eq!(w["list"], "spectrum/apps");
    let dns = json!({ "type": "CNAME", "name": "ssh.carbonforge.dev" });
    assert_eq!(w["key"], json!({ "dns": dns, "protocol": "tcp/22" }));
    // Cloudflare names the Worker by its tag, which the code reads by the name.
    assert_eq!(
        w["body"],
        json!({ "dns": dns, "protocol": "tcp/22", "traffic_type": "worker",
                "origin_worker_id": { "$worker": "nuclear-notes-production" } })
    );
    assert_eq!(w["create"], json!({ "method": "POST", "path": "" }));
    assert_eq!(w["update"], json!({ "method": "PUT", "path": "/{id}" }));
    assert_eq!(w["delete"], "/{id}");
}

#[test]
fn a_bad_spectrum_application_is_refused() {
    let refused = |from: &str, to: &str, needle: &str| {
        let p = parse(&SPECTRUM.replace(from, to)).unwrap_err();
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    };
    refused(
        "name: ssh.carbonforge.dev",
        "name: a.b.com",
        "name must be in its zone",
    );
    refused(", script: nuclear-notes-production", "", "needs script");
    refused(
        "account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9",
        "",
        "account_id",
    );
    for protocol in ["tcp/22-23", "tcp/0", "tcp/+22", "tcp/70000", "ssh"] {
        refused("tcp/22", protocol, "one TCP or UDP port");
    }
}

#[test]
fn the_generated_code_reads_every_page_and_writes_only_when_applying() {
    let m = parse(WORKERS_AND_PAGES).expect("valid");
    for (_, call) in m.calls(&cloudflare(), true) {
        let ProviderCall::Execute { args, .. } = call else {
            panic!("expected an execute call")
        };
        let code = args["code"].as_str().unwrap();
        assert!(code.starts_with("async () => {"), "{code}");
        assert!(code.contains("total_pages"), "{code}");
        assert!(code.contains("if (want.check)"), "{code}");
        assert_eq!(args["account_id"], "7a1b2c3d4e5f60718293a4b5c6d7e8f9");
    }
}

#[test]
fn a_value_never_escapes_its_literal() {
    let yaml = WORKERS_AND_PAGES.replace(
        "observability: { enabled: true }",
        r#"tags: ["\"; await cloudflare.request({method:\"DELETE\"}); \"`${1}`"]"#,
    );
    let m = parse(&yaml).expect("valid");
    let w = &wants(&m, true)[2].1;
    assert_eq!(
        w["body"]["tags"][0],
        "\"; await cloudflare.request({method:\"DELETE\"}); \"`${1}`"
    );
}

const POLICY_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: pool-health }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: vm, kind: lb_pool, name: pool-a, origins: [ { name: a, address: 192.0.2.1, enabled: true } ] }
    - id: mail
      kind: notification_policy
      name: pool a is down or back
      alert_type: load_balancing_health_alert
      filters: { pools: [vm], new_health: [Unhealthy, Healthy], event_source: [pool, origin] }
      mechanisms: { email: [ { id: ops@example.com } ] }
"#;

/// A notification policy is an object of the account found by its name; its
/// `filters.pools` names pools of the state by id and is sent as `pool_id`.
#[test]
fn a_notification_policy_names_its_pools_by_id() {
    let m = parse(POLICY_STATE).expect("valid");
    let w = &wants(&m, true)[1].1;
    assert_eq!(w["scope"], "account");
    assert_eq!(w["collection"], "alerting/v3/policies");
    assert_eq!(w["name_field"], "name");
    assert_eq!(w["name"], "pool a is down or back");
    assert_eq!(
        w["body"],
        json!({
            "name": "pool a is down or back",
            "alert_type": "load_balancing_health_alert",
            "enabled": true,
            "filters": {
                "pool_id": [{ "$ref": {
                    "collection": "load_balancers/pools", "name_field": "name", "name": "pool-a",
                } }],
                "new_health": ["Unhealthy", "Healthy"],
                "event_source": ["pool", "origin"],
            },
            "mechanisms": { "email": [{ "id": "ops@example.com" }] },
        })
    );
}

/// A pool that another state declares is named by its name at Cloudflare.
#[test]
fn a_notification_policy_names_a_pool_of_another_state_by_name() {
    let m = parse(&POLICY_STATE.replace("pools: [vm]", "pools: [vm, { name: pool-b }]"))
        .expect("valid");
    let pools = wants(&m, true)[1].1["body"]["filters"]["pool_id"].clone();
    assert_eq!(pools[0]["$ref"]["name"], "pool-a");
    assert_eq!(
        pools[1],
        json!({ "$ref": {
            "collection": "load_balancers/pools", "name_field": "name", "name": "pool-b",
        } })
    );
}

/// A filter or a health word Cloudflare does not have would leave a policy
/// that never mails, so each is refused before anything is asked.
#[test]
fn a_notification_policy_that_could_stay_silent_is_refused() {
    for (from, to, problem) in [
        ("load_balancing_health_alert", "dos_attack_l7", "alert_type"),
        ("pools: [vm]", "pools: []", "needs filters.pools"),
        (
            "pools: [vm]",
            "pools: [nope]",
            "filters.pools must be the id of a lb_pool",
        ),
        ("pools: [vm]", "pool_id: [vm]", "and no other field"),
        (
            "pools: [vm]",
            "pools: [{ name: a, id: b }]",
            "filters.pools",
        ),
        ("[Unhealthy, Healthy]", "[unhealthy]", "filters.new_health"),
        ("[pool, origin]", "[]", "filters.event_source"),
        (
            "email: [ { id: ops@example.com } ]",
            "email: []",
            "mechanisms.email",
        ),
        (
            "{ id: ops@example.com }",
            "ops@example.com",
            "mechanisms.email",
        ),
        ("email: [", "webhooks: [", "mechanisms.email"),
    ] {
        assert!(POLICY_STATE.contains(from), "{from}");
        let p = parse(&POLICY_STATE.replace(from, to)).expect_err(to);
        assert!(p.iter().any(|x| x.contains(problem)), "{to}: {p:?}");
    }
}

const ZONE_SETTINGS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zone-settings }
spec:
  provider: cloudflare
  resources:
    - { id: origin-pulls, kind: zone_setting, zone: myzaru.com, setting: tls_client_auth, value: "on" }
    - { id: encryption, kind: zone_setting, zone: myzaru.com, setting: ssl, value: strict }
"#;

/// A zone's setting is one object of its zone, read and patched: it is never
/// created or deleted, and it needs no account.
#[test]
fn a_zone_setting_is_patched_in_its_zone() {
    let m = parse(ZONE_SETTINGS_STATE).expect("valid");
    let all = wants(&m, true);
    for (i, setting, value) in [(0, "tls_client_auth", "on"), (1, "ssl", "strict")] {
        let w = &all[i].1;
        assert_eq!(w["scope"], "zone");
        assert_eq!(w["zone"], "myzaru.com");
        assert_eq!(w["account"], Value::Null);
        assert_eq!(w["single"], true);
        assert_eq!(w["list"], format!("settings/{setting}"));
        assert_eq!(w["body"], json!({ "value": value }));
        assert_eq!(w["create"], Value::Null);
        assert_eq!(w["update"], json!({ "method": "PATCH", "path": "" }));
        assert_eq!(w["delete"], Value::Null);
    }
}

/// Only a listed setting with one of its own values is taken, so a state
/// cannot reach any other path of the zone.
#[test]
fn bad_zone_settings_are_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-settings }
spec:
  provider: cloudflare
  resources:
    - { id: a, kind: zone_setting, setting: ssl, value: strict }
    - { id: b, kind: zone_setting, zone: myzaru.com, value: "on" }
    - { id: c, kind: zone_setting, zone: myzaru.com, setting: development_mode, value: "on" }
    - { id: d, kind: zone_setting, zone: myzaru.com, setting: "../dns_records", value: "on" }
    - { id: e, kind: zone_setting, zone: myzaru.com, setting: ssl, value: "on" }
    - { id: f, kind: zone_setting, zone: myzaru.com, setting: tls_client_auth, value: true }
    - { id: g, kind: zone_setting, zone: myzaru.com, setting: tls_client_auth }
    - { id: h, kind: zone_setting, zone: myzaru.com, setting: ssl, state: absent }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (zone_setting): needs zone",
        "[1] (zone_setting): needs setting",
        "[2] (zone_setting): setting must be one of",
        "[3] (zone_setting): setting must be one of",
        "[4] (zone_setting): value of ssl must be one of off, flexible, full, strict",
        "[5] (zone_setting): value of tls_client_auth must be one of on, off",
        "[6] (zone_setting): value of tls_client_auth must be one of on, off",
        "[7] (zone_setting): a zone's setting cannot be absent",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
}

const DATA_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: game-dev }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: db, kind: d1_database, name: game-dev, primary_location_hint: enam }
    - { id: bundles, kind: r2_bucket, name: game-bundles-dev, locationHint: enam }
"#;

/// A database and a bucket are found by their exact names and created; they
/// are never updated or deleted, and where they are placed is said only when
/// they are created, because Cloudflare takes it as a hint.
#[test]
fn a_database_and_a_bucket_are_created_by_name_and_never_deleted() {
    let m = parse(DATA_STATE).expect("valid");
    let all = wants(&m, true);
    let hints = [
        json!({ "primary_location_hint": "enam" }),
        json!({ "locationHint": "enam" }),
    ];
    for (i, list, name) in [
        (0, "d1/database", "game-dev"),
        (1, "r2/buckets", "game-bundles-dev"),
    ] {
        let w = &all[i].1;
        assert_eq!(w["scope"], "account");
        assert_eq!(w["account"], "7a1b2c3d4e5f60718293a4b5c6d7e8f9");
        assert_eq!(w["list"], list);
        assert_eq!(w["key"], json!({ "name": name }));
        assert_eq!(w["body"], json!({ "name": name }));
        assert_eq!(w["create_only"], hints[i]);
        assert_eq!(w["create"], json!({ "method": "POST", "path": "" }));
        assert_eq!(w["update"], Value::Null);
        assert_eq!(w["delete"], Value::Null);
    }
}

/// A database or bucket holds data, so a state cannot declare it absent; an
/// unknown field is refused rather than sent or ignored.
#[test]
fn bad_databases_and_buckets_are_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-data }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: a, kind: d1_database }
    - { id: b, kind: d1_database, name: "../workers" }
    - { id: c, kind: d1_database, name: game, state: absent }
    - { id: d, kind: d1_database, name: game, primary_location_hint: mars }
    - { id: e, kind: d1_database, name: game, colour: red }
    - { id: f, kind: r2_bucket }
    - { id: g, kind: r2_bucket, name: Game_Bundles }
    - { id: h, kind: r2_bucket, name: game-bundles, state: absent }
    - { id: i, kind: r2_bucket, name: game-bundles, locationHint: mars }
    - { id: j, kind: r2_bucket, name: game-bundles, public: true }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (d1_database): needs name",
        "[1] (d1_database): name must be a D1 database's name",
        "[2] (d1_database): cannot be absent",
        "[3] (d1_database): primary_location_hint must be one of",
        "[4] (d1_database): takes only name and primary_location_hint",
        "[5] (r2_bucket): needs name",
        "[6] (r2_bucket): name must be an R2 bucket's name",
        "[7] (r2_bucket): cannot be absent",
        "[8] (r2_bucket): locationHint must be one of",
        "[9] (r2_bucket): takes only name and locationHint",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
    let no_account = DATA_STATE.replace("  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9\n", "");
    let p = parse(&no_account).unwrap_err();
    for at in ["[0] (d1_database)", "[1] (r2_bucket)"] {
        assert!(
            p.iter().any(|x| x.contains(at) && x.contains("account_id")),
            "{at}: {p:?}"
        );
    }
}

/// A rule that would delete a whole bucket, or that no one can read back as
/// it was meant, is refused before anything is asked.
#[test]
fn a_bad_bucket_lifecycle_is_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-lifecycle }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: a, kind: r2_bucket_lifecycle, delete_after_days: { gone/: 30 } }
    - { id: b, kind: r2_bucket_lifecycle, bucket: "../copies", delete_after_days: { gone/: 30 } }
    - { id: c, kind: r2_bucket_lifecycle, bucket: copies }
    - { id: d, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { "": 30 } }
    - { id: e, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { gone: 30 } }
    - { id: f, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { gone/: 0 } }
    - { id: g, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { gone/: "30" } }
    - { id: h, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: {}, state: absent }
    - { id: i, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: {}, prefix: gone/ }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (r2_bucket_lifecycle): needs bucket",
        "[1] (r2_bucket_lifecycle): bucket must be an R2 bucket's name",
        "[2] (r2_bucket_lifecycle): needs delete_after_days",
        "[3] (r2_bucket_lifecycle): delete_after_days: each prefix must be a folder",
        "[4] (r2_bucket_lifecycle): delete_after_days: each prefix must be a folder",
        "[5] (r2_bucket_lifecycle): delete_after_days: each number of days must be whole",
        "[6] (r2_bucket_lifecycle): delete_after_days: each number of days must be whole",
        "[7] (r2_bucket_lifecycle): cannot be absent",
        "[8] (r2_bucket_lifecycle): takes only bucket and delete_after_days",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
}

/// A lock that names no time, or that a state would take away, is refused
/// before anything is asked.
#[test]
fn a_bad_bucket_lock_is_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-lock }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: a, kind: r2_bucket_lock, keep_days: 365 }
    - { id: b, kind: r2_bucket_lock, bucket: "../copies", keep_days: 365 }
    - { id: c, kind: r2_bucket_lock, bucket: copies }
    - { id: d, kind: r2_bucket_lock, bucket: copies, keep_days: 0 }
    - { id: e, kind: r2_bucket_lock, bucket: copies, keep_days: "365" }
    - { id: f, kind: r2_bucket_lock, bucket: copies, keep_days: 3651 }
    - { id: g, kind: r2_bucket_lock, bucket: copies, keep_days: 365, state: absent }
    - { id: h, kind: r2_bucket_lock, bucket: copies, keep_days: 365, prefix: gone/ }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (r2_bucket_lock): needs bucket",
        "[1] (r2_bucket_lock): bucket must be an R2 bucket's name",
        "[2] (r2_bucket_lock): needs keep_days",
        "[3] (r2_bucket_lock): needs keep_days",
        "[4] (r2_bucket_lock): needs keep_days",
        "[5] (r2_bucket_lock): needs keep_days",
        "[6] (r2_bucket_lock): cannot be absent",
        "[7] (r2_bucket_lock): takes only bucket and keep_days",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
}

const CONTAINERS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: app-containers }
spec:
  provider: cloudflare
  account_id: 0123456789abcdef0123456789abcdef
  resources:
    - { id: app, kind: container_application, name: example-app, max_instances: 10 }
"#;

/// A container application is found by its name and only its limit is sent:
/// its image and its rollout belong to the deploy that made it.
#[test]
fn a_container_applications_limit_is_patched_alone() {
    assert!(CLOUDFLARE_KINDS.contains(&"container_application"));
    let m = parse(CONTAINERS_STATE).expect("valid");
    let w = &wants(&m, true)[0].1;
    assert_eq!(w["scope"], "account");
    assert_eq!(w["account"], "0123456789abcdef0123456789abcdef");
    assert_eq!(w["list"], "containers/applications");
    assert_eq!(w["key"], json!({ "name": "example-app" }));
    assert_eq!(w["body"], json!({ "max_instances": 10 }));
    assert_eq!(w["create"], Value::Null);
    assert_eq!(w["update"], json!({ "method": "PATCH", "path": "/{id}" }));
    assert_eq!(w["delete"], Value::Null);
}

/// A limit that would stop the application, and a field that belongs to its
/// deploy, are refused before anything is asked.
#[test]
fn a_bad_container_application_is_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-containers }
spec:
  provider: cloudflare
  account_id: 0123456789abcdef0123456789abcdef
  resources:
    - { id: a, kind: container_application, max_instances: 4 }
    - { id: b, kind: container_application, name: "../app", max_instances: 4 }
    - { id: c, kind: container_application, name: app }
    - { id: d, kind: container_application, name: app, max_instances: 0 }
    - { id: e, kind: container_application, name: app, max_instances: "4" }
    - { id: f, kind: container_application, name: app, max_instances: 1.5 }
    - { id: g, kind: container_application, name: app, max_instances: 4, state: absent }
    - { id: h, kind: container_application, name: app, max_instances: 4, configuration: { image: x } }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (container_application): needs name",
        "[1] (container_application): name must be a container application's name",
        "[2] (container_application): needs max_instances",
        "[3] (container_application): needs max_instances",
        "[4] (container_application): needs max_instances",
        "[5] (container_application): needs max_instances",
        "[6] (container_application): cannot be absent",
        "[7] (container_application): takes only name and max_instances",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
    let no_account =
        CONTAINERS_STATE.replace("  account_id: 0123456789abcdef0123456789abcdef\n", "");
    let p = parse(&no_account).unwrap_err();
    assert!(p.iter().any(|x| x.contains("account_id")), "{p:?}");
}

const SETTINGS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: app-settings }
spec:
  provider: cloudflare
  account_id: 0123456789abcdef0123456789abcdef
  resources:
    - { id: store, kind: kv_namespace, title: app-settings }
    - { id: signup, kind: kv_entry, namespace: app-settings, key: switch/signup, value: "on" }
"#;

/// A namespace is found by its title and created; it is never renamed or
/// deleted, because it holds data. An entry names its namespace by that title,
/// since Cloudflare gives the id only when the namespace is made.
#[test]
fn a_kv_namespace_is_found_by_title_and_an_entry_names_it_so() {
    for kind in ["kv_namespace", "kv_entry"] {
        assert!(CLOUDFLARE_KINDS.contains(&kind), "{kind}");
    }
    let m = parse(SETTINGS_STATE).expect("valid");
    let all = wants(&m, true);
    let space = &all[0].1;
    assert_eq!(space["scope"], "account");
    assert_eq!(space["account"], "0123456789abcdef0123456789abcdef");
    assert_eq!(space["list"], "storage/kv/namespaces");
    assert_eq!(space["key"], json!({ "title": "app-settings" }));
    assert_eq!(space["body"], json!({ "title": "app-settings" }));
    assert_eq!(space["create"], json!({ "method": "POST", "path": "" }));
    assert_eq!(space["update"], Value::Null);
    assert_eq!(space["delete"], Value::Null);
    assert_eq!(
        all[1].1,
        json!({
            "account": "0123456789abcdef0123456789abcdef",
            "namespace": "app-settings",
            "key": "switch/signup",
            "value": "on",
            "present": true,
            "check": true,
        })
    );
}

/// A value that YAML read as something other than text is refused: an unquoted
/// `on` may arrive as true, and the app would read another word than was meant.
#[test]
fn a_bad_kv_namespace_or_entry_is_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-settings }
spec:
  provider: cloudflare
  account_id: 0123456789abcdef0123456789abcdef
  resources:
    - { id: a, kind: kv_namespace }
    - { id: b, kind: kv_namespace, title: "../app" }
    - { id: c, kind: kv_namespace, title: app, state: absent }
    - { id: d, kind: kv_namespace, title: app, colour: red }
    - { id: e, kind: kv_entry, key: a, value: "1" }
    - { id: f, kind: kv_entry, namespace: "../app", key: a, value: "1" }
    - { id: g, kind: kv_entry, namespace: app, value: "1" }
    - { id: h, kind: kv_entry, namespace: app, key: "a b", value: "1" }
    - { id: i, kind: kv_entry, namespace: app, key: "..", value: "1" }
    - { id: j, kind: kv_entry, namespace: app, key: a }
    - { id: k, kind: kv_entry, namespace: app, key: a, value: true }
    - { id: l, kind: kv_entry, namespace: app, key: a, value: "" }
    - { id: m, kind: kv_entry, namespace: app, key: a, value: "1", ttl: 60 }
    - { id: n, kind: kv_entry, namespace: app, key: a, value: "1", state: absent }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (kv_namespace): needs title",
        "[1] (kv_namespace): title must be a KV namespace's title",
        "[2] (kv_namespace): cannot be absent",
        "[3] (kv_namespace): takes only title",
        "[4] (kv_entry): needs namespace",
        "[5] (kv_entry): namespace must be a KV namespace's title",
        "[6] (kv_entry): needs key",
        "[7] (kv_entry): key must be",
        "[8] (kv_entry): key must be",
        "[9] (kv_entry): needs value",
        "[10] (kv_entry): needs value",
        "[11] (kv_entry): needs value",
        "[12] (kv_entry): takes only namespace, key and value",
        "[13] (kv_entry): an absent entry takes no value",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }
    let no_account = SETTINGS_STATE.replace("  account_id: 0123456789abcdef0123456789abcdef\n", "");
    let p = parse(&no_account).unwrap_err();
    for at in ["[0] (kv_namespace)", "[1] (kv_entry)"] {
        assert!(
            p.iter().any(|x| x.contains(at) && x.contains("account_id")),
            "{at}: {p:?}"
        );
    }
}

#[test]
fn bad_workers_and_pages_resources_are_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-web }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: a, kind: worker_route, zone: myzaru.com, pattern: "ask.other.com/*", script: zaru-web }
    - { id: b, kind: worker_route, zone: myzaru.com, pattern: "b.myzaru.com/*" }
    - { id: c, kind: worker_domain, zone: myzaru.com, hostname: c.other.com, service: zaru-web }
    - { id: d, kind: worker_settings, script: "../accounts", observability: { enabled: true } }
    - { id: e, kind: worker_settings, script: zaru-web, state: absent }
    - { id: f, kind: pages_project, name: zaru-marketing }
    - { id: g, kind: pages_domain, name: myzaru.com }
    - { id: h, kind: pages_project, name: "Bad Name", production_branch: main }
"#;
    let p = parse(bad).unwrap_err();
    for needle in [
        "[0] (worker_route): pattern must be in its zone",
        "[1] (worker_route): needs script",
        "[2] (worker_domain): hostname must be in its zone",
        "[3] (worker_settings): script must be",
        "[4] (worker_settings): a Worker's settings cannot be absent",
        "[5] (pages_project): needs production_branch",
        "[6] (pages_domain): needs project",
        "[7] (pages_project): name must be a Pages",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }

    let no_account =
        WORKERS_AND_PAGES.replace("  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9\n", "");
    let p = parse(&no_account).unwrap_err();
    for at in [
        "[1] (worker_domain)",
        "[2] (worker_settings)",
        "[3] (pages_project)",
        "[4] (pages_domain)",
    ] {
        assert!(
            p.iter().any(|x| x.contains(at) && x.contains("account_id")),
            "{at}: {p:?}"
        );
    }
    // A route belongs to its zone, not to the account.
    assert!(!p.iter().any(|x| x.contains("[0] (worker_route)")), "{p:?}");
}
