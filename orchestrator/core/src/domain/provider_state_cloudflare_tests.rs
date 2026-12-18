// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `cloudflare` generator's Workers and Pages kinds (AEGIS ADR-157 D11):
//! a Worker's route, its custom domain and its script settings, a Pages
//! project and a Pages project's custom domain, each one call of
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
  account_id: 7f696bea9939feff1d6d2d902be9bc3c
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
    assert_eq!(w["account"], "7f696bea9939feff1d6d2d902be9bc3c");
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
        assert_eq!(args["account_id"], "7f696bea9939feff1d6d2d902be9bc3c");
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

#[test]
fn bad_workers_and_pages_resources_are_refused_with_every_problem() {
    let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: bad-web }
spec:
  provider: cloudflare
  account_id: 7f696bea9939feff1d6d2d902be9bc3c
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
        "[0] (worker_route): pattern \"ask.other.com/*\" is not in the zone",
        "[1] (worker_route): needs script",
        "[2] (worker_domain): hostname \"c.other.com\" is not in the zone",
        "[3] (worker_settings): script \"../accounts\"",
        "[4] (worker_settings): a Worker's settings cannot be absent",
        "[5] (pages_project): needs production_branch",
        "[6] (pages_domain): needs project",
        "[7] (pages_project): name \"Bad Name\"",
    ] {
        assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
    }

    let no_account =
        WORKERS_AND_PAGES.replace("  account_id: 7f696bea9939feff1d6d2d902be9bc3c\n", "");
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
