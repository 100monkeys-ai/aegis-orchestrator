// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `cloudflare` generator's code, run (AEGIS ADR-157 D11): each test
//! runs one resource's generated code under `node` against a fake
//! `cloudflare.request` that answers as Cloudflare's API does, and reads
//! what the code answered and which requests it sent.
//!
//! A read Cloudflare failed or answered without a list is the object's
//! failure, with Cloudflare's errors; it is never read as "nothing there",
//! so a plan never says "would create" and an apply never writes an object
//! it could not read. A custom domain is read by its hostname, as
//! Cloudflare's API filters it; a list is read to its last page, whether
//! `result_info` gives `total_pages` or only `per_page` and `total_count`.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use super::*;
use crate::domain::provider_registration::{ProviderCall, CLOUDFLARE_KINDS};

const ACCOUNT: &str = "7a1b2c3d4e5f60718293a4b5c6d7e8f9";
const ZONE_ID: &str = "c1b2a3d4e5f60718293a4b5c6d7e8f90";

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

/// The generated code of the one resource `resource` (a YAML flow map) in
/// a state of the account, planned (`check`) or applied.
fn code_of(resource: &str, check: bool) -> String {
    let yaml = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: {{ name: t }}\nspec:\n  provider: cloudflare\n  account_id: {ACCOUNT}\n  resources:\n    - {resource}\n"
    );
    let m = ProviderStateManifest::parse(&yaml, Some(&cloudflare())).expect("valid");
    let calls = m.calls(&cloudflare(), check);
    let (_, call) = calls.into_iter().last().expect("one call");
    match call {
        ProviderCall::Execute { args, .. } => args["code"].as_str().unwrap().to_string(),
        other => panic!("expected an execute call, got {other:?}"),
    }
}

/// What the code answered, the requests it sent, `"METHOD path"` each, and
/// the bodies of those that had one.
struct Ran {
    out: Value,
    sent: Vec<String>,
    bodies: Vec<Value>,
}

impl Ran {
    fn status(&self) -> &str {
        self.out["status"].as_str().unwrap_or_default()
    }
    fn diff(&self) -> &str {
        self.out["diff"].as_str().unwrap_or_default()
    }
    fn wrote(&self) -> bool {
        self.sent.iter().any(|s| !s.starts_with("GET "))
    }
}

/// The fake API: each rule `{method?, path, query?, answer | pages}`
/// answers a request whose path (without its query) is `path`, whose query
/// holds every pair of `query`, and whose method is `method` (GET when
/// absent); `pages` answers by the `page` parameter (1 when absent). The
/// first rule that matches answers; a request no rule matches is answered
/// as Cloudflare answers an unknown route, which `cloudflare.request`
/// throws for.
const HARNESS: &str = r#"
const rules = JSON.parse(process.argv[process.argv.length - 1]);
const sent = [];
const bodies = [];
globalThis.cloudflare = {
  request: async ({ method, path, body }) => {
    sent.push(method + " " + path);
    if (body !== undefined) bodies.push(body);
    const url = new URL("https://api.cloudflare.com/client/v4" + path);
    const bare = url.pathname.replace("/client/v4", "");
    const rule = rules.find((r) => (r.method || "GET") === method && r.path === bare
      && Object.entries(r.query || {}).every(([k, v]) => url.searchParams.get(k) === v));
    if (!rule) throw new Error("Cloudflare API error: " + method + " " + path + " returned HTTP 404.");
    if (rule.pages) return rule.pages[url.searchParams.get("page") || "1"] ?? { success: true, result: [], result_info: {} };
    return rule.answer;
  },
};
let code = "";
process.stdin.on("data", (d) => (code += d));
process.stdin.on("end", async () => {
  const fn = eval(code);
  const out = await fn();
  console.log(JSON.stringify({ out, sent, bodies }));
});
"#;

fn run(code: &str, rules: Value) -> Ran {
    let mut child = Command::new("node")
        .arg("-e")
        .arg(HARNESS)
        .arg(rules.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("node runs the generated code (the test needs node on PATH)");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(code.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the code threw: {}\n{code}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: Value = serde_json::from_slice(&output.stdout).expect("one JSON line");
    Ran {
        out: answer["out"].clone(),
        sent: answer["sent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect(),
        bodies: answer["bodies"].as_array().unwrap().clone(),
    }
}

fn ok(result: Value) -> Value {
    json!({ "success": true, "errors": [], "messages": [], "result": result })
}

fn refused() -> Value {
    json!({ "success": false, "errors": [{ "code": 10000, "message": "Authentication error" }], "messages": [], "result": null })
}

fn zone_rule() -> Value {
    json!({ "path": "/zones", "query": { "name": "myzaru.com" }, "answer": ok(json!([{ "id": ZONE_ID, "name": "myzaru.com" }])) })
}

const ASK_STAGING: &str = "{ id: ask-staging, kind: worker_domain, zone: myzaru.com, hostname: ask-staging.myzaru.com, service: zaru-web-staging }";

fn ask_staging_domain() -> Value {
    json!({
        "id": "dom-1", "hostname": "ask-staging.myzaru.com", "service": "zaru-web-staging",
        "environment": "production", "zone_name": "myzaru.com", "zone_id": ZONE_ID
    })
}

/// The coordinator's finding: the custom domain exists, and Cloudflare
/// answers it to a read by its hostname; the plan finds it in place. An
/// unfiltered list that does not hold it is never what decides.
#[test]
fn a_worker_domain_is_read_by_its_hostname_and_found_in_place() {
    let domains = format!("/accounts/{ACCOUNT}/workers/domains");
    let ran = run(
        &code_of(ASK_STAGING, true),
        json!([
            { "path": domains, "query": { "hostname": "ask-staging.myzaru.com" }, "answer": ok(json!([ask_staging_domain()])) },
            { "path": domains, "answer": ok(json!([])) },
        ]),
    );
    assert_eq!(
        (ran.status(), ran.diff()),
        ("ok", "in place"),
        "{:?}",
        ran.sent
    );
    assert!(
        ran.sent
            .iter()
            .any(|s| s.starts_with(&format!("GET {domains}?"))
                && s.contains("hostname=ask-staging.myzaru.com")),
        "the domain was not read by its hostname: {:?}",
        ran.sent
    );
}

/// A refused read fails the object with Cloudflare's errors, planned or
/// applied, and an apply writes nothing.
#[test]
fn a_refused_read_fails_the_object_with_cloudflares_errors() {
    let domains = format!("/accounts/{ACCOUNT}/workers/domains");
    for check in [true, false] {
        let ran = run(
            &code_of(ASK_STAGING, check),
            json!([{ "path": domains, "answer": refused() }]),
        );
        assert_eq!(ran.status(), "failed", "check {check}: {}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
        assert!(!ran.diff().contains("would create"), "{}", ran.out);
        assert!(!ran.wrote(), "check {check}: wrote {:?}", ran.sent);
    }
}

/// An answer with no list (`result` null or not an array) is not an empty
/// list: the object fails and nothing is written.
#[test]
fn an_answer_without_a_list_fails_the_object() {
    let domains = format!("/accounts/{ACCOUNT}/workers/domains");
    for answer in [
        json!({ "success": true, "result": null }),
        json!({ "success": true, "result": { "id": "x" } }),
        json!({ "errors": [] }),
    ] {
        let ran = run(
            &code_of(ASK_STAGING, false),
            json!([{ "path": domains, "answer": answer }]),
        );
        assert_eq!(ran.status(), "failed", "{answer}: {}", ran.out);
        assert!(!ran.wrote(), "{answer}: wrote {:?}", ran.sent);
    }
}

/// A list whose `result_info` gives `per_page` and `total_count` but no
/// `total_pages` is read to its last page.
#[test]
fn a_list_without_total_pages_is_read_to_its_last_page() {
    let projects = format!("/accounts/{ACCOUNT}/pages/projects");
    let info = json!({ "page": 1, "per_page": 2, "count": 2, "total_count": 3 });
    let ran = run(
        &code_of(
            "{ id: m, kind: pages_project, name: zaru-marketing, production_branch: main }",
            true,
        ),
        json!([{ "path": projects, "pages": {
            "1": { "success": true, "result": [{ "name": "aegis-docs" }, { "name": "100monkeys" }], "result_info": info },
            "2": { "success": true, "result": [{ "name": "zaru-marketing", "production_branch": "main" }],
                   "result_info": { "page": 2, "per_page": 2, "count": 1, "total_count": 3 } },
        } }]),
    );
    assert_eq!(
        (ran.status(), ran.diff()),
        ("ok", "in place"),
        "{:?}",
        ran.sent
    );
}

/// A list that ignores `page` and answers everything each time is read
/// once: the second page repeats the first and ends the read.
#[test]
fn a_list_that_ignores_page_is_not_read_twice() {
    let projects = format!("/accounts/{ACCOUNT}/pages/projects");
    let all = json!({ "success": true, "result": [{ "name": "zaru-marketing", "production_branch": "main" }, { "name": "aegis-docs" }],
                      "result_info": { "per_page": 2 } });
    let ran = run(
        &code_of(
            "{ id: m, kind: pages_project, name: zaru-marketing, production_branch: main }",
            true,
        ),
        json!([{ "path": projects, "answer": all }]),
    );
    assert_eq!(
        (ran.status(), ran.diff()),
        ("ok", "in place"),
        "{:?}",
        ran.sent
    );
}

/// A worker route still plans in place from its zone's routes.
#[test]
fn a_worker_route_plans_in_place() {
    let ran = run(
        &code_of(
            "{ id: ask, kind: worker_route, zone: myzaru.com, pattern: \"ask.myzaru.com/*\", script: zaru-web-production }",
            true,
        ),
        json!([
            zone_rule(),
            { "path": format!("/zones/{ZONE_ID}/workers/routes"), "answer": ok(json!([
                { "id": "r-1", "pattern": "ask.myzaru.com/*", "script": "zaru-web-production" }
            ])) },
        ]),
    );
    assert_eq!(
        (ran.status(), ran.diff()),
        ("ok", "in place"),
        "{}",
        ran.out
    );
}

const ORIGIN_PULLS: &str =
    "{ id: aop, kind: zone_setting, zone: myzaru.com, setting: tls_client_auth, value: \"on\" }";

/// The setting's read, answering `value`, and what its PATCH answers.
fn setting_rules(value: &str, patched: Value) -> Value {
    let path = format!("/zones/{ZONE_ID}/settings/tls_client_auth");
    json!([
        zone_rule(),
        { "path": path, "answer": ok(json!({ "id": "tls_client_auth", "value": value, "editable": true })) },
        { "method": "PATCH", "path": path, "answer": patched },
    ])
}

/// A zone's setting that has the declared value is in place, and an apply
/// writes nothing.
#[test]
fn a_zone_setting_with_its_declared_value_is_in_place() {
    for check in [true, false] {
        let ran = run(
            &code_of(ORIGIN_PULLS, check),
            setting_rules("on", refused()),
        );
        assert_eq!(
            (ran.status(), ran.diff()),
            ("ok", "in place"),
            "{}",
            ran.out
        );
        assert!(!ran.wrote(), "check {check}: wrote {:?}", ran.sent);
    }
}

/// A plan names the setting, the value it has and the value it would get, and
/// writes nothing; an apply sends one PATCH and names the same.
#[test]
fn a_zone_setting_says_from_what_to_what_it_changes() {
    let patched = ok(json!({ "id": "tls_client_auth", "value": "on" }));
    let plan = run(
        &code_of(ORIGIN_PULLS, true),
        setting_rules("off", patched.clone()),
    );
    assert_eq!(plan.status(), "changed", "{}", plan.out);
    assert_eq!(
        plan.diff(),
        r#"would set tls_client_auth from "off" to "on""#
    );
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);

    let apply = run(&code_of(ORIGIN_PULLS, false), setting_rules("off", patched));
    assert_eq!(apply.status(), "changed", "{}", apply.out);
    assert_eq!(apply.diff(), r#"set tls_client_auth from "off" to "on""#);
    let differs = json!([{ "name": "tls_client_auth", "from": "off", "to": "on" }]);
    assert_eq!(apply.out["differs"], differs);
    let writes: Vec<_> = apply
        .sent
        .iter()
        .filter(|s| !s.starts_with("GET "))
        .collect();
    assert_eq!(
        writes,
        [&format!("PATCH /zones/{ZONE_ID}/settings/tls_client_auth")]
    );
}

/// A change Cloudflare refuses fails the object with its errors: it is never
/// answered as set.
#[test]
fn a_refused_zone_setting_change_fails_with_cloudflares_errors() {
    let ran = run(
        &code_of(ORIGIN_PULLS, false),
        setting_rules("off", refused()),
    );
    assert_eq!(ran.status(), "failed", "{}", ran.out);
    assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
}

const DATABASE: &str = "{ id: db, kind: d1_database, name: game-dev, primary_location_hint: enam }";
const BUCKET: &str = "{ id: b, kind: r2_bucket, name: game-bundles-dev, locationHint: enam }";
const DATABASE_ID: &str = "00000000-0000-4000-8000-0000000000d1";

/// Cloudflare answers a database's list as a list, and a bucket's list under
/// `buckets`; both filters match a part of a name.
fn data_rules(databases: Value, buckets: Value, created: Value) -> Value {
    let d1 = format!("/accounts/{ACCOUNT}/d1/database");
    let r2 = format!("/accounts/{ACCOUNT}/r2/buckets");
    json!([
        { "path": d1, "query": { "name": "game-dev" }, "answer": ok(databases) },
        { "path": r2, "query": { "name_contains": "game-bundles-dev" }, "answer": ok(json!({ "buckets": buckets })) },
        { "method": "POST", "path": d1, "answer": created },
        { "method": "POST", "path": r2, "answer": created },
    ])
}

/// A database that is there is in place, whatever its placement, and its id
/// is named: a Worker's configuration needs it. A bucket has no id.
#[test]
fn a_database_and_a_bucket_that_are_there_are_in_place() {
    let rules = data_rules(
        json!([{ "uuid": DATABASE_ID, "name": "game-dev" }]),
        json!([{ "name": "game-bundles-dev", "location": "WEUR" }]),
        refused(),
    );
    for check in [true, false] {
        let db = run(&code_of(DATABASE, check), rules.clone());
        assert_eq!(db.status(), "ok", "{}", db.out);
        assert_eq!(db.diff(), format!("in place, id {DATABASE_ID}"));
        let bucket = run(&code_of(BUCKET, check), rules.clone());
        assert_eq!(
            (bucket.status(), bucket.diff()),
            ("ok", "in place"),
            "{}",
            bucket.out
        );
        assert!(!db.wrote() && !bucket.wrote());
    }
}

/// One whose name only contains the declared name is another object: a plan
/// says it would create the declared one, and an apply creates it.
#[test]
fn a_database_and_a_bucket_are_created_when_only_a_longer_name_is_there() {
    let rules = data_rules(
        json!([{ "uuid": "other", "name": "game-dev-2" }]),
        json!([{ "name": "old-game-bundles-dev" }]),
        ok(json!({ "uuid": DATABASE_ID, "name": "x" })),
    );
    for (resource, name, path, id) in [
        (
            DATABASE,
            "game-dev",
            "d1/database",
            format!(", id {DATABASE_ID}"),
        ),
        (BUCKET, "game-bundles-dev", "r2/buckets", String::new()),
    ] {
        let plan = run(&code_of(resource, true), rules.clone());
        assert_eq!(
            (plan.status(), plan.diff()),
            ("changed", format!("would create {name}").as_str()),
            "{}",
            plan.out
        );
        assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);
        let apply = run(&code_of(resource, false), rules.clone());
        assert_eq!(apply.diff(), format!("created {name}{id}"), "{}", apply.out);
        let writes: Vec<_> = apply
            .sent
            .iter()
            .filter(|s| !s.starts_with("GET "))
            .collect();
        assert_eq!(writes, [&format!("POST /accounts/{ACCOUNT}/{path}")]);
    }
}

/// A create Cloudflare refuses fails the object with its errors: it is never
/// answered as created.
#[test]
fn a_refused_create_fails_with_cloudflares_errors() {
    for resource in [DATABASE, BUCKET] {
        let ran = run(
            &code_of(resource, false),
            data_rules(json!([]), json!([]), refused()),
        );
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
    }
}

const SPECTRUM: &str = "{ id: ssh, kind: spectrum_application, zone: myzaru.com, name: ssh.myzaru.com, protocol: tcp/22, script: zaru-web }";
const WORKER_TAG: &str = "e1f2a3b4c5d60718293a4b5c6d7e8f90";

/// The zone's applications and the account's Workers, and what a write
/// answers.
fn spectrum_rules(apps: Value, workers: Value) -> Value {
    let path = format!("/zones/{ZONE_ID}/spectrum/apps");
    json!([
        zone_rule(),
        { "path": path, "answer": ok(apps) },
        { "path": format!("/accounts/{ACCOUNT}/workers/scripts"), "answer": ok(workers) },
        { "method": "POST", "path": path, "answer": ok(json!({ "id": "app-1" })) },
        { "method": "PUT", "path": format!("{path}/app-1"), "answer": ok(json!({ "id": "app-1" })) },
    ])
}

fn spectrum_app(protocol: &str, worker: &str) -> Value {
    json!({
        "id": "app-1", "protocol": protocol, "traffic_type": "worker", "origin_worker_id": worker,
        "dns": { "name": "ssh.myzaru.com", "type": "CNAME" }, "tls": "off"
    })
}

/// An application is found by its hostname and its port, whatever else
/// Cloudflare answers of it, and its Worker is compared by its tag.
#[test]
fn a_spectrum_application_is_compared_by_its_workers_tag() {
    let workers = json!([{ "id": "other", "tag": "t-0" }, { "id": "zaru-web", "tag": WORKER_TAG }]);
    let there = spectrum_rules(json!([spectrum_app("tcp/22", WORKER_TAG)]), workers.clone());
    for check in [true, false] {
        let ran = run(&code_of(SPECTRUM, check), there.clone());
        assert_eq!(
            (ran.status(), ran.diff()),
            ("ok", "in place"),
            "{}",
            ran.out
        );
        assert!(!ran.wrote(), "check {check}: wrote {:?}", ran.sent);
    }

    let moved = spectrum_rules(json!([spectrum_app("tcp/22", "t-0")]), workers.clone());
    let ran = run(&code_of(SPECTRUM, false), moved);
    assert_eq!(ran.diff(), "set origin_worker_id", "{}", ran.out);

    let another_port = spectrum_rules(json!([spectrum_app("tcp/2222", WORKER_TAG)]), workers);
    let plan = run(&code_of(SPECTRUM, true), another_port.clone());
    assert_eq!(plan.diff(), "would create ssh.myzaru.com tcp/22");
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);
    let apply = run(&code_of(SPECTRUM, false), another_port);
    assert_eq!(apply.diff(), "created ssh.myzaru.com tcp/22");
}

/// A Worker that is not there yet fails the application, planned or applied,
/// and nothing is written.
#[test]
fn a_spectrum_application_needs_its_worker() {
    for check in [true, false] {
        let ran = run(
            &code_of(SPECTRUM, check),
            spectrum_rules(json!([]), json!([{ "id": "other", "tag": "t-0" }])),
        );
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("no Worker zaru-web"), "{}", ran.out);
        assert!(!ran.wrote(), "check {check}: wrote {:?}", ran.sent);
    }
}

/// A refused zone lookup fails the object with Cloudflare's errors, not
/// "no zone".
#[test]
fn a_refused_zone_lookup_fails_with_cloudflares_errors() {
    let ran = run(
        &code_of(
            "{ id: ask, kind: worker_route, zone: myzaru.com, pattern: \"ask.myzaru.com/*\", script: zaru-web-production }",
            true,
        ),
        json!([{ "path": "/zones", "answer": refused() }]),
    );
    assert_eq!(ran.status(), "failed", "{}", ran.out);
    assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
}

/// A DNS record whose records read was refused fails; it is never "would
/// create", and an apply writes nothing.
#[test]
fn a_dns_record_whose_read_failed_is_not_created() {
    let record = "{ id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com, proxied: true }";
    for (check, answer) in [
        (true, refused()),
        (false, refused()),
        (false, json!({ "success": true, "result": null })),
    ] {
        let ran = run(
            &code_of(record, check),
            json!([
                zone_rule(),
                { "path": format!("/zones/{ZONE_ID}/dns_records"), "answer": answer },
            ]),
        );
        assert_eq!(ran.status(), "failed", "{answer}: {}", ran.out);
        assert!(!ran.wrote(), "{answer}: wrote {:?}", ran.sent);
    }
}

/// A pool and a notification policy about it; `code_of` runs the last one.
const POLICY: &str = "{ id: vm, kind: lb_pool, name: pool-a, origins: [ { name: a, address: 192.0.2.1 } ] }
    - { id: mail, kind: notification_policy, name: pool a, alert_type: load_balancing_health_alert, filters: { pools: [vm], new_health: [Unhealthy, Healthy], event_source: [pool, origin] }, mechanisms: { email: [ { id: ops@example.com } ] } }";

/// The rules of an account that holds pool-a and the policies `held`.
fn policy_rules(held: Value) -> Vec<Value> {
    vec![
        json!({ "path": format!("/accounts/{ACCOUNT}/load_balancers/pools"),
                "answer": { "success": true, "result": [{ "id": "p1", "name": "pool-a" }] } }),
        json!({ "path": format!("/accounts/{ACCOUNT}/alerting/v3/policies"),
                "answer": { "success": true, "result": held } }),
    ]
}

/// The order Cloudflare answers a policy's filters in is no difference; a
/// filter that is missing is one.
#[test]
fn a_notification_policy_is_in_place_in_any_order() {
    let held = |health: Value| {
        json!([{ "id": "n1", "name": "pool a", "alert_type": "load_balancing_health_alert",
                 "enabled": true, "created": "2026-12-25T00:00:00Z",
                 "filters": { "pool_id": ["p1"], "new_health": health, "event_source": ["origin", "pool"] },
                 "mechanisms": { "email": [{ "id": "ops@example.com" }], "webhooks": [] } }])
    };
    let ran = run(
        &code_of(POLICY, false),
        json!(policy_rules(held(json!(["Healthy", "Unhealthy"])))),
    );
    assert_eq!(
        (ran.status(), ran.diff()),
        ("ok", "in place"),
        "{}",
        ran.out
    );
    assert!(!ran.wrote(), "wrote {:?}", ran.sent);

    let ran = run(
        &code_of(POLICY, true),
        json!(policy_rules(held(json!(["Healthy"])))),
    );
    assert_eq!((ran.status(), ran.diff()), ("changed", "would set filters"));
    assert!(!ran.wrote(), "wrote {:?}", ran.sent);
}

/// A plan of a new policy names those of the same alert type that are there
/// already, since each of them sends its own mail.
#[test]
fn a_plan_of_a_notification_policy_names_the_ones_alike() {
    let alike = json!([
        { "id": "n1", "name": "made by hand", "alert_type": "load_balancing_health_alert" },
        { "id": "n2", "name": "certificates", "alert_type": "universal_ssl_event_type" },
    ]);
    let ran = run(&code_of(POLICY, true), json!(policy_rules(alike)));
    assert_eq!(ran.status(), "changed", "{}", ran.out);
    assert_eq!(
        ran.diff(),
        "would create pool a; already there with the same alert_type: made by hand"
    );
    let ran = run(&code_of(POLICY, true), json!(policy_rules(json!([]))));
    assert_eq!(ran.diff(), "would create pool a");
}

/// Without its right the token's read or write is refused, by an answer or
/// by an error: the policy fails, and the failure names the right.
#[test]
fn a_refused_notification_policy_names_the_right_the_token_needs() {
    let path = format!("/accounts/{ACCOUNT}/alerting/v3/policies");
    let mut write_refused = policy_rules(json!([]));
    write_refused.push(json!({ "method": "POST", "path": path, "answer": refused() }));
    for (case, check, rules) in [
        (
            "read answered",
            true,
            json!([{ "path": path, "answer": refused() }]),
        ),
        ("read thrown", true, json!([])),
        ("write answered", false, json!(write_refused)),
        ("write thrown", false, json!(policy_rules(json!([])))),
    ] {
        let ran = run(&code_of(POLICY, check), rules);
        assert_eq!(ran.status(), "failed", "{case}: {}", ran.out);
        assert!(
            ran.diff()
                .ends_with("; if the token was refused, it needs the right Notifications Write"),
            "{case}: {}",
            ran.out
        );
    }
}

/// A pool list that is refused is no matter of the policies' right.
#[test]
fn a_refused_pool_list_does_not_name_the_right_for_policies() {
    let rules = json!([
        { "path": format!("/accounts/{ACCOUNT}/alerting/v3/policies"), "answer": ok(json!([])) },
        { "path": format!("/accounts/{ACCOUNT}/load_balancers/pools"), "answer": refused() },
    ]);
    for check in [true, false] {
        let ran = run(&code_of(POLICY, check), rules.clone());
        assert_eq!(ran.status(), "failed", "check {check}: {}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
        assert!(!ran.diff().contains("Notifications"), "{}", ran.out);
        assert!(!ran.wrote(), "wrote {:?}", ran.sent);
    }
}

const LIFECYCLE: &str =
    "{ id: keep, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: { gone/: 30 } }";

/// The rule Cloudflare gives every new bucket: it deletes no object.
fn unfinished_uploads() -> Value {
    json!({
        "id": "Default Multipart Abort Rule", "enabled": true, "conditions": { "prefix": "" },
        "abortMultipartUploadsTransition": { "condition": { "type": "Age", "maxAge": 604800 } }
    })
}

fn deletes(id: &str, prefix: &str, seconds: u64) -> Value {
    json!({
        "id": id, "enabled": true, "conditions": { "prefix": prefix },
        "deleteObjectsTransition": { "condition": { "type": "Age", "maxAge": seconds } }
    })
}

/// The account's buckets, the rules of `copies` and what a write answers.
fn lifecycle_rules(buckets: Value, rules: Value, written: Value) -> Value {
    let path = format!("/accounts/{ACCOUNT}/r2/buckets");
    let rules_path = format!("{path}/copies/lifecycle");
    json!([
        { "path": path, "query": { "name_contains": "copies" }, "answer": ok(json!({ "buckets": buckets })) },
        { "path": rules_path, "answer": ok(json!({ "rules": rules })) },
        { "method": "PUT", "path": rules_path, "answer": written },
    ])
}

fn copies() -> Value {
    json!([{ "name": "copies" }])
}

/// A bucket that deletes what is declared and nothing else is in place, by
/// whatever name the rule goes and whatever stands beside it.
#[test]
fn a_buckets_declared_deletion_is_in_place() {
    let held = json!([
        deletes("made by hand", "gone/", 2_592_000),
        unfinished_uploads()
    ]);
    for check in [true, false] {
        let ran = run(
            &code_of(LIFECYCLE, check),
            lifecycle_rules(copies(), held.clone(), refused()),
        );
        assert_eq!(
            (ran.status(), ran.diff()),
            ("ok", "in place"),
            "{}",
            ran.out
        );
        assert!(!ran.wrote(), "wrote {:?}", ran.sent);
    }
}

/// Cloudflare takes all of a bucket's rules at once. The declared one is
/// added, one that would delete other objects goes, and one that deletes no
/// object is sent back as it was; the plan names each change first.
#[test]
fn a_buckets_deletion_is_set_and_an_undeclared_one_is_dropped() {
    let held = json!([unfinished_uploads(), deletes("everything", "", 86_400)]);
    let rules = lifecycle_rules(copies(), held, ok(json!({})));
    let change = "delete objects under gone/ after 30 days, drop the rule everything";
    let plan = run(&code_of(LIFECYCLE, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        ("changed", format!("would {change}").as_str())
    );
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);

    let apply = run(&code_of(LIFECYCLE, false), rules);
    assert_eq!((apply.status(), apply.diff()), ("changed", change));
    assert_eq!(
        apply.bodies,
        [json!({ "rules": [
            unfinished_uploads(),
            deletes("delete gone/ after 30 days", "gone/", 2_592_000),
        ] })]
    );
}

/// Another number of days, or a rule that is switched off, is not the
/// declared one.
#[test]
fn a_buckets_deletion_with_another_age_or_switched_off_is_replaced() {
    let mut off = deletes("old", "gone/", 2_592_000);
    off["enabled"] = json!(false);
    for old in [deletes("old", "gone/", 86_400), off] {
        let ran = run(
            &code_of(LIFECYCLE, true),
            lifecycle_rules(copies(), json!([old]), refused()),
        );
        assert_eq!(
            ran.diff(),
            "would delete objects under gone/ after 30 days, drop the rule old",
            "{}",
            ran.out
        );
    }
}

/// With nothing declared to be deleted, a rule that deletes goes.
#[test]
fn a_bucket_that_is_to_delete_nothing_loses_its_deletions() {
    let ran = run(
        &code_of(
            "{ id: keep, kind: r2_bucket_lifecycle, bucket: copies, delete_after_days: {} }",
            false,
        ),
        lifecycle_rules(copies(), json!([deletes("old", "", 86_400)]), ok(json!({}))),
    );
    assert_eq!(ran.diff(), "drop the rule old", "{}", ran.out);
    assert_eq!(ran.bodies, [json!({ "rules": [] })]);
}

/// A state may declare the bucket and its rule together: the plan says the
/// bucket is not there yet, and an apply without it fails.
#[test]
fn a_rule_of_a_bucket_that_is_not_there_yet() {
    let rules = lifecycle_rules(json!([{ "name": "old-copies" }]), json!([]), refused());
    let plan = run(&code_of(LIFECYCLE, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        (
            "changed",
            "no bucket copies yet; would delete objects under gone/ after 30 days"
        )
    );
    let apply = run(&code_of(LIFECYCLE, false), rules);
    assert_eq!(apply.status(), "failed", "{}", apply.out);
    assert!(apply.diff().contains("no bucket copies"), "{}", apply.out);
    assert!(!apply.wrote(), "wrote {:?}", apply.sent);
}

/// Rules that cannot be read are never taken for none, and a write that is
/// refused is never answered as set.
#[test]
fn a_buckets_rules_that_cannot_be_read_or_written_fail() {
    let path = format!("/accounts/{ACCOUNT}/r2/buckets");
    let unread = json!([
        { "path": path, "answer": ok(json!({ "buckets": copies() })) },
        { "path": format!("{path}/copies/lifecycle"), "answer": refused() },
    ]);
    for (check, rules) in [
        (true, json!([{ "path": path, "answer": refused() }])),
        (true, unread.clone()),
        (false, unread),
        (false, lifecycle_rules(copies(), json!([]), refused())),
    ] {
        let ran = run(&code_of(LIFECYCLE, check), rules);
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
    }
}

const LOCK: &str = "{ id: kept, kind: r2_bucket_lock, bucket: copies, keep_days: 365 }";

fn locks(id: &str, condition: Value) -> Value {
    json!({ "id": id, "enabled": true, "condition": condition })
}

fn for_days(days: u64) -> Value {
    json!({ "type": "Age", "maxAgeSeconds": days * 86_400 })
}

/// The account's buckets, the lock rules of `copies` and what a write answers.
fn lock_rules(buckets: Value, rules: Value, written: Value) -> Value {
    let path = format!("/accounts/{ACCOUNT}/r2/buckets");
    let rules_path = format!("{path}/copies/lock");
    json!([
        { "path": path, "query": { "name_contains": "copies" }, "answer": ok(json!({ "buckets": buckets })) },
        { "path": rules_path, "answer": ok(json!({ "rules": rules })) },
        { "method": "PUT", "path": rules_path, "answer": written },
    ])
}

/// A bucket whose every object is kept as long as declared, or longer, is in
/// place, by whatever name the rule goes.
#[test]
fn a_bucket_that_keeps_its_objects_long_enough_is_in_place() {
    let mut empty_prefix = locks("by hand", for_days(365));
    empty_prefix["prefix"] = json!("");
    for held in [
        locks("by hand", for_days(365)),
        empty_prefix,
        locks("longer", for_days(400)),
        locks("for good", json!({ "type": "Indefinite" })),
    ] {
        for check in [true, false] {
            let ran = run(
                &code_of(LOCK, check),
                lock_rules(copies(), json!([held]), refused()),
            );
            assert_eq!(
                (ran.status(), ran.diff()),
                ("ok", "in place"),
                "{held}: {}",
                ran.out
            );
            assert!(!ran.wrote(), "wrote {:?}", ran.sent);
        }
    }
}

/// Cloudflare replaces all of a bucket's lock rules in one write, so every
/// rule that is held is sent back as it was read: this kind lengthens what a
/// bucket keeps and never shortens it. The plan writes nothing.
#[test]
fn a_buckets_lock_is_added_beside_every_rule_it_has() {
    let mut folder = locks("folder", for_days(3650));
    folder["prefix"] = json!("bundle/");
    let held = json!([folder, locks("short", for_days(30))]);
    let rules = lock_rules(copies(), held.clone(), ok(json!({})));
    let change = "keep every object for 365 days";
    let plan = run(&code_of(LOCK, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        ("changed", format!("would {change}").as_str()),
        "{}",
        plan.out
    );
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);

    let apply = run(&code_of(LOCK, false), rules);
    assert_eq!((apply.status(), apply.diff()), ("changed", change));
    assert_eq!(
        apply.bodies,
        [json!({ "rules": [held[0], held[1], locks("keep-365-days", for_days(365))] })]
    );
}

/// A rule that is switched off, or that covers one folder alone, does not keep
/// the bucket. One of this kind's own name is switched on again, not doubled.
#[test]
fn a_lock_that_is_off_or_covers_a_folder_is_not_the_buckets() {
    let mut off = locks("keep-365-days", for_days(365));
    off["enabled"] = json!(false);
    let ran = run(
        &code_of(LOCK, false),
        lock_rules(copies(), json!([off]), ok(json!({}))),
    );
    assert_eq!(ran.status(), "changed", "{}", ran.out);
    assert_eq!(
        ran.bodies,
        [json!({ "rules": [locks("keep-365-days", for_days(365))] })]
    );

    let mut folder = locks("folder", for_days(365));
    folder["prefix"] = json!("gone/");
    let ran = run(
        &code_of(LOCK, true),
        lock_rules(copies(), json!([folder]), refused()),
    );
    assert_eq!(ran.diff(), "would keep every object for 365 days");
}

/// A state may declare the bucket and its lock together: the plan says the
/// bucket is not there yet, and an apply without it fails.
#[test]
fn a_lock_of_a_bucket_that_is_not_there_yet() {
    let rules = lock_rules(json!([{ "name": "old-copies" }]), json!([]), refused());
    let plan = run(&code_of(LOCK, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        (
            "changed",
            "no bucket copies yet; would keep every object for 365 days"
        )
    );
    let apply = run(&code_of(LOCK, false), rules);
    assert_eq!(apply.status(), "failed", "{}", apply.out);
    assert!(apply.diff().contains("no bucket copies"), "{}", apply.out);
    assert!(!apply.wrote(), "wrote {:?}", apply.sent);
}

/// The bucket `copies`, what reading its lock answers, and a write that is
/// taken.
fn lock_answer(answer: Value) -> Value {
    let path = format!("/accounts/{ACCOUNT}/r2/buckets");
    json!([
        { "path": path, "answer": ok(json!({ "buckets": copies() })) },
        { "path": format!("{path}/copies/lock"), "answer": answer },
        { "method": "PUT", "path": format!("{path}/copies/lock"), "answer": ok(json!({})) },
    ])
}

/// Cloudflare marks `rules` optional in what reading a lock answers: a result
/// without it is a bucket that has no rule yet.
#[test]
fn a_bucket_whose_lock_names_no_rules_has_none() {
    let rules = lock_answer(ok(json!({})));
    let plan = run(&code_of(LOCK, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        ("changed", "would keep every object for 365 days"),
        "{}",
        plan.out
    );
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);

    let apply = run(&code_of(LOCK, false), rules);
    assert_eq!(apply.status(), "changed", "{}", apply.out);
    assert_eq!(
        apply.bodies,
        [json!({ "rules": [locks("keep-365-days", for_days(365))] })]
    );
}

/// Lock rules that cannot be read are never taken for none, or a write would
/// drop them; and a write that is refused is never answered as set.
#[test]
fn a_buckets_lock_that_cannot_be_read_or_written_fails() {
    let path = format!("/accounts/{ACCOUNT}/r2/buckets");
    let read = lock_answer;
    for (check, rules) in [
        (true, json!([{ "path": path, "answer": refused() }])),
        (true, read(refused())),
        (false, read(refused())),
        (false, lock_rules(copies(), json!([]), refused())),
    ] {
        let ran = run(&code_of(LOCK, check), rules);
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
    }
    for answer in [
        ok(json!({ "rules": "none" })),
        ok(json!({ "rules": null })),
        ok(json!([])),
        ok(json!("none")),
        ok(Value::Null),
    ] {
        let ran = run(&code_of(LOCK, false), read(answer));
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(!ran.wrote(), "wrote {:?}", ran.sent);
    }
}

const CONTAINERS: &str =
    "{ id: app, kind: container_application, name: example-app, max_instances: 10 }";

/// The account's container applications, the declared one with `limit`, and
/// what a change answers.
fn container_rules(limit: Value, changed: Value) -> Value {
    let path = format!("/accounts/{ACCOUNT}/containers/applications");
    json!([
        { "path": path, "answer": ok(json!([
            { "id": "c-0", "name": "example-app-old", "max_instances": 10 },
            { "id": "c-1", "name": "example-app", "max_instances": limit, "instances": 0,
              "configuration": { "image": "registry.example.com/app@sha256:00" } },
        ])) },
        { "method": "PATCH", "path": format!("{path}/c-1"), "answer": changed },
    ])
}

/// An application that has its declared limit is in place.
#[test]
fn a_container_application_with_its_limit_is_in_place() {
    for check in [true, false] {
        let ran = run(
            &code_of(CONTAINERS, check),
            container_rules(json!(10), refused()),
        );
        assert_eq!(
            (ran.status(), ran.diff()),
            ("ok", "in place"),
            "{}",
            ran.out
        );
        assert!(!ran.wrote(), "check {check}: wrote {:?}", ran.sent);
    }
}

/// A plan names both limits and writes nothing. An apply sends the limit alone
/// in one PATCH of the application, and asks for no rollout.
#[test]
fn a_container_applications_limit_says_from_what_to_what_it_changes() {
    let rules = container_rules(json!(4), ok(json!({ "id": "c-1" })));
    let plan = run(&code_of(CONTAINERS, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        ("changed", "would set max_instances from 4 to 10"),
        "{}",
        plan.out
    );
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);

    let apply = run(&code_of(CONTAINERS, false), rules);
    assert_eq!(
        (apply.status(), apply.diff()),
        ("changed", "set max_instances from 4 to 10"),
        "{}",
        apply.out
    );
    let differs = json!([{ "name": "max_instances", "from": 4, "to": 10 }]);
    assert_eq!(apply.out["differs"], differs);
    let writes: Vec<_> = apply
        .sent
        .iter()
        .filter(|s| !s.starts_with("GET "))
        .collect();
    assert_eq!(
        writes,
        [&format!(
            "PATCH /accounts/{ACCOUNT}/containers/applications/c-1"
        )]
    );
    assert_eq!(apply.bodies, [json!({ "max_instances": 10 })]);
}

/// An application without a limit is told as such.
#[test]
fn a_container_application_without_a_limit_gets_one() {
    let plan = run(
        &code_of(CONTAINERS, true),
        container_rules(Value::Null, refused()),
    );
    assert_eq!(
        plan.diff(),
        "would set max_instances from null to 10",
        "{}",
        plan.out
    );
}

/// An application that is not there is made by its deploy, never here; one
/// that cannot be read or changed is a failure with Cloudflare's errors.
#[test]
fn a_container_application_that_is_missing_or_refused_fails() {
    let path = format!("/accounts/{ACCOUNT}/containers/applications");
    for check in [true, false] {
        let ran = run(
            &code_of(CONTAINERS, check),
            json!([{ "path": path, "answer": ok(json!([])) }]),
        );
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("does not exist"), "{}", ran.out);
        assert!(!ran.wrote(), "wrote {:?}", ran.sent);
    }
    for (check, rules) in [
        (true, json!([{ "path": path, "answer": refused() }])),
        (false, container_rules(json!(4), refused())),
    ] {
        let ran = run(&code_of(CONTAINERS, check), rules);
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
    }
}

const NAMESPACE: &str = "{ id: store, kind: kv_namespace, title: app-settings }";
const ENTRY: &str =
    "{ id: signup, kind: kv_entry, namespace: app-settings, key: switch/signup, value: \"on\" }";

/// The account's KV namespaces.
fn namespaces() -> Value {
    json!([
        { "id": "kv-0", "title": "app-settings-old" },
        { "id": "kv-1", "title": "app-settings" },
    ])
}

/// The namespaces, what the entry holds, and what a write answers. Cloudflare
/// answers null for a key that is not there.
fn entry_rules(held: Value, written: Value) -> Value {
    let path = format!("/accounts/{ACCOUNT}/storage/kv/namespaces");
    json!([
        { "path": path, "answer": ok(namespaces()) },
        { "method": "POST", "path": format!("{path}/kv-1/bulk/get"),
          "answer": ok(json!({ "values": { "switch/signup": held } })) },
        { "method": "PUT", "path": format!("{path}/kv-1/bulk"), "answer": written },
        { "method": "DELETE", "path": format!("{path}/kv-1/values/switch%2Fsignup"), "answer": written },
    ])
}

/// The requests that change something: reading an entry is a POST too.
fn kv_writes(ran: &Ran) -> Vec<&String> {
    ran.sent
        .iter()
        .filter(|s| !s.starts_with("GET ") && !s.ends_with("/bulk/get"))
        .collect()
}

/// A namespace that is there is told with its id, which a Worker's
/// configuration needs; one that is not is created by its title.
#[test]
fn a_kv_namespace_is_in_place_or_created_and_told_with_its_id() {
    let path = format!("/accounts/{ACCOUNT}/storage/kv/namespaces");
    let held = run(
        &code_of(NAMESPACE, true),
        json!([{ "path": path, "answer": ok(namespaces()) }]),
    );
    assert_eq!(
        (held.status(), held.diff()),
        ("ok", "in place, id kv-1"),
        "{}",
        held.out
    );

    let rules = json!([
        { "path": path, "answer": ok(json!([])) },
        { "method": "POST", "path": path, "answer": ok(json!({ "id": "kv-2", "title": "app-settings" })) },
    ]);
    let plan = run(&code_of(NAMESPACE, true), rules.clone());
    assert_eq!(plan.diff(), "would create app-settings", "{}", plan.out);
    assert!(!plan.wrote(), "a plan wrote {:?}", plan.sent);
    let apply = run(&code_of(NAMESPACE, false), rules);
    assert_eq!(
        (apply.status(), apply.diff()),
        ("changed", "created app-settings, id kv-2"),
        "{}",
        apply.out
    );
    assert_eq!(apply.bodies, [json!({ "title": "app-settings" })]);
}

/// An entry that holds its value is in place.
#[test]
fn a_kv_entry_with_its_value_is_in_place() {
    for check in [true, false] {
        let ran = run(&code_of(ENTRY, check), entry_rules(json!("on"), refused()));
        assert_eq!(
            (ran.status(), ran.diff()),
            ("ok", "in place"),
            "{}",
            ran.out
        );
        assert!(kv_writes(&ran).is_empty(), "wrote {:?}", ran.sent);
    }
}

/// A plan names the value before and after and writes nothing; an apply writes
/// this one key, so every other entry stays.
#[test]
fn a_kv_entry_says_from_what_to_what_it_changes() {
    let taken = ok(json!({ "successful_key_count": 1, "unsuccessful_keys": [] }));
    let rules = entry_rules(json!("off"), taken);
    let plan = run(&code_of(ENTRY, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        ("changed", r#"would set switch/signup from "off" to "on""#),
        "{}",
        plan.out
    );
    assert!(kv_writes(&plan).is_empty(), "a plan wrote {:?}", plan.sent);

    let apply = run(&code_of(ENTRY, false), rules);
    assert_eq!(
        (apply.status(), apply.diff()),
        ("changed", r#"set switch/signup from "off" to "on""#),
        "{}",
        apply.out
    );
    let differs = json!([{ "name": "switch/signup", "from": "off", "to": "on" }]);
    assert_eq!(apply.out["differs"], differs);
    assert_eq!(
        kv_writes(&apply),
        [&format!(
            "PUT /accounts/{ACCOUNT}/storage/kv/namespaces/kv-1/bulk"
        )]
    );
    assert_eq!(
        apply.bodies,
        [
            json!({ "keys": ["switch/signup"] }),
            json!([{ "key": "switch/signup", "value": "on" }]),
        ]
    );
}

/// An entry that is not there is added, and one declared absent is taken away.
#[test]
fn a_kv_entry_is_added_and_removed() {
    let added = run(&code_of(ENTRY, true), entry_rules(Value::Null, refused()));
    assert_eq!(
        added.diff(),
        r#"would set switch/signup to "on"; it has no value"#,
        "{}",
        added.out
    );
    assert_eq!(added.out["object"], "added");

    let absent = "{ id: signup, kind: kv_entry, namespace: app-settings, key: switch/signup, state: absent }";
    let none = run(&code_of(absent, false), entry_rules(Value::Null, refused()));
    assert_eq!((none.status(), none.diff()), ("ok", "absent"));
    let rules = entry_rules(json!("off"), ok(json!({})));
    let plan = run(&code_of(absent, true), rules.clone());
    assert_eq!(plan.diff(), r#"would delete switch/signup, now "off""#);
    assert!(kv_writes(&plan).is_empty(), "a plan wrote {:?}", plan.sent);
    let gone = run(&code_of(absent, false), rules);
    assert_eq!(gone.out["object"], "removed", "{}", gone.out);
    assert_eq!(
        kv_writes(&gone),
        [&format!(
            "DELETE /accounts/{ACCOUNT}/storage/kv/namespaces/kv-1/values/switch%2Fsignup"
        )]
    );
}

/// A state may declare the namespace and its entry together: the plan says the
/// namespace is not there yet, and an apply without it fails.
#[test]
fn a_kv_entry_of_a_namespace_that_is_not_there_yet() {
    let path = format!("/accounts/{ACCOUNT}/storage/kv/namespaces");
    let rules = json!([{ "path": path, "answer": ok(json!([])) }]);
    let plan = run(&code_of(ENTRY, true), rules.clone());
    assert_eq!(
        (plan.status(), plan.diff()),
        (
            "changed",
            r#"no namespace app-settings yet; would set switch/signup to "on""#
        ),
        "{}",
        plan.out
    );
    let apply = run(&code_of(ENTRY, false), rules);
    assert_eq!(apply.status(), "failed", "{}", apply.out);
    assert!(
        apply.diff().contains("no namespace app-settings"),
        "{}",
        apply.out
    );
    assert!(!apply.wrote(), "wrote {:?}", apply.sent);
}

/// What cannot be read is never taken for an empty entry, two namespaces of one
/// title are not chosen between, and a write that is refused, whole or for this
/// key, is not answered as set.
#[test]
fn a_kv_entry_that_cannot_be_read_or_written_fails() {
    let path = format!("/accounts/{ACCOUNT}/storage/kv/namespaces");
    let read = |answer: Value| {
        json!([
            { "path": path, "answer": ok(namespaces()) },
            { "method": "POST", "path": format!("{path}/kv-1/bulk/get"), "answer": answer },
        ])
    };
    for (check, rules) in [
        (true, json!([{ "path": path, "answer": refused() }])),
        (true, read(refused())),
        (false, read(refused())),
        (false, entry_rules(json!("off"), refused())),
    ] {
        let ran = run(&code_of(ENTRY, check), rules);
        assert_eq!(ran.status(), "failed", "{}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
    }
    let twice = json!([{ "id": "kv-1", "title": "app-settings" }, { "id": "kv-2", "title": "app-settings" }]);
    let partly = ok(json!({ "successful_key_count": 0, "unsuccessful_keys": ["switch/signup"] }));
    for rules in [
        read(ok(json!({}))),
        read(ok(Value::Null)),
        json!([{ "path": path, "answer": ok(twice) }]),
        entry_rules(json!("off"), partly),
    ] {
        let ran = run(&code_of(ENTRY, false), rules);
        assert_eq!(ran.status(), "failed", "{}", ran.out);
    }
}

/// A write Cloudflare refuses is the object's failure, not a change.
#[test]
fn a_refused_load_balancing_write_fails_with_cloudflares_errors() {
    let path = format!("/accounts/{ACCOUNT}/load_balancers/monitors");
    let ran = run(
        &code_of(
            "{ id: m, kind: lb_monitor, description: edge readiness, type: https }",
            false,
        ),
        json!([
            { "path": path, "answer": { "success": true, "result": [] } },
            { "method": "POST", "path": path, "answer": refused() },
        ]),
    );
    assert_eq!(ran.status(), "failed", "{}", ran.out);
    assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
}

/// A Load Balancing monitor whose list read was refused fails with
/// Cloudflare's errors; it is never created.
#[test]
fn a_load_balancing_object_whose_read_failed_is_not_created() {
    let monitor = "{ id: m, kind: lb_monitor, description: edge readiness, type: https }";
    for check in [true, false] {
        let ran = run(
            &code_of(monitor, check),
            json!([{ "path": format!("/accounts/{ACCOUNT}/load_balancers/monitors"), "answer": refused() }]),
        );
        assert_eq!(ran.status(), "failed", "check {check}: {}", ran.out);
        assert!(ran.diff().contains("Authentication error"), "{}", ran.out);
        assert!(!ran.wrote(), "wrote {:?}", ran.sent);
    }
}
