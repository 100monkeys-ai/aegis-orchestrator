// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The check of a manifest and the published schema say the same, for every
//! kind of resource (ADR-157 E6).

use serde_json::{json, Value};

use super::schema;
use crate::domain::host_state::{HostStateManifest, RESOURCE_KINDS};

/// One resource of each kind, with every field it takes.
fn full(kind: &str) -> Value {
    let mut r = match kind {
        "file" => json!({ "path": "/etc/motd", "content": "hi", "state": "present",
            "owner": "root", "group": "root", "mode": "0644" }),
        "directory" => json!({ "path": "/srv/x", "owner": "root", "group": "root",
            "mode": "0755" }),
        "package" => json!({ "name": "chrony", "state": "absent" }),
        "service" => json!({ "name": "chrony", "enabled": true, "running": false,
            "watch": ["first"] }),
        "user" => json!({ "name": "web", "uid": 1200, "groups": ["www"], "shell": "/bin/sh",
            "linger": true }),
        "group" => json!({ "name": "www", "gid": 1200 }),
        "sysctl" => json!({ "key": "vm.swappiness", "value": 10 }),
        "firewall" => json!({ "rule": "allow 443/tcp", "state": "present" }),
        "command" => json!({ "run": ["touch", "/a"], "creates": "/a", "unless": "test -e /a",
            "onlyif": ["true"], "read": false, "watch": ["first"] }),
        "pod" => json!({ "name": "web", "spec": "kind: Pod", "user": "web", "network": "web",
            "ip": "10.89.0.5", "watch": ["first"], "healthy_within": 60,
            "wait_for": { "containers": "web-step-", "seconds": 180 } }),
        "certificate" => json!({ "pki": "pki/issue/web", "openbao": "https://bao",
            "role_id": "((secret.role))", "secret_id": "((secret.id))", "common_name": "web",
            "alt_names": ["web.local"], "ip_sans": ["10.0.0.1"], "cert_path": "/etc/web.crt",
            "key_path": "/etc/web.key", "ca_path": "/etc/ca.crt", "owner": "web",
            "group": "web", "container_uid": 100, "renew_before_hours": 24 }),
        other => panic!("no example of {other}"),
    };
    r["id"] = json!("it");
    r["kind"] = json!(kind);
    r
}

fn state(resource: &Value) -> Value {
    json!({
        "apiVersion": "100monkeys.ai/v1", "kind": "HostState",
        "metadata": { "name": "web" },
        "spec": {
            "target": "All",
            "vars": { "mode": "644", "state": "present" },
            "secrets": { "role": "web#role", "id": "web#id" },
            "resources": [
                { "id": "first", "kind": "directory", "path": "/srv" },
                resource,
            ],
        },
    })
}

/// What the check says of a state with `resource`; a manifest in JSON is YAML.
fn check(resource: &Value) -> Vec<String> {
    HostStateManifest::parse(&state(resource).to_string())
        .err()
        .unwrap_or_default()
}

fn schema_admits(resource: &Value) -> bool {
    jsonschema::validator_for(&schema())
        .expect("the schema is one")
        .is_valid(&state(resource))
}

#[test]
fn every_kind_with_all_its_fields_is_admitted_by_both() {
    for kind in RESOURCE_KINDS {
        let r = full(kind);
        assert_eq!(check(&r), Vec::<String>::new(), "{kind}");
        assert!(schema_admits(&r), "{kind}");
    }
}

#[test]
fn a_field_a_kind_does_not_take_is_refused_by_both_and_never_repeated() {
    for kind in RESOURCE_KINDS {
        let mut r = full(kind);
        r["hunter2"] = json!("hunter3");
        let said = check(&r).join("\n");
        assert!(
            said.contains(&format!(
                "spec.resources[1] ({kind}) has a field it does not take"
            )),
            "{said}"
        );
        assert!(!said.contains("hunter"), "{said}");
        assert!(!schema_admits(&r), "{kind}");
    }
}

#[test]
fn the_nearest_known_name_is_offered() {
    let mut r = full("file");
    r["onwer"] = json!("root");
    let said = check(&r).join("\n");
    assert!(said.contains("did you mean owner?"), "{said}");
    assert!(!said.contains("onwer"), "{said}");
}

/// A host passes over a field that holds something else in silence:
/// `enabled: "yes"` enabled nothing.
#[test]
fn a_field_that_holds_something_else_is_refused_by_both() {
    for kind in RESOURCE_KINDS {
        let whole = full(kind);
        for name in whole.as_object().unwrap().keys() {
            if matches!(name.as_str(), "id" | "kind") {
                continue;
            }
            for wrong in [json!({ "hunter2": 1 }), Value::Null] {
                let mut r = whole.clone();
                r[name] = wrong;
                let said = check(&r).join("\n");
                assert!(
                    said.contains(&format!("({kind}): {name} must be")),
                    "{said}"
                );
                assert!(!said.contains("hunter2"), "{said}");
                assert!(!schema_admits(&r), "{kind}.{name}");
            }
        }
    }
    for (kind, name, wrong) in [
        ("service", "enabled", json!("yes")),
        ("user", "uid", json!("1200")),
        ("file", "mode", json!(644)),
        ("file", "mode", json!("rw-r--r--")),
        ("file", "state", json!("gone")),
        ("command", "run", json!(["touch", 1])),
    ] {
        let mut r = full(kind);
        r[name] = wrong;
        assert!(!check(&r).is_empty(), "{kind}.{name}");
        assert!(!schema_admits(&r), "{kind}.{name}");
    }
}

/// `state: absent` on a user created the user.
#[test]
fn a_kind_that_cannot_be_absent_does_not_take_a_state() {
    for kind in [
        "directory",
        "service",
        "user",
        "group",
        "pod",
        "certificate",
    ] {
        let mut r = full(kind);
        r["state"] = json!("absent");
        let said = check(&r).join("\n");
        assert!(said.contains("a field it does not take"), "{said}");
        assert!(!schema_admits(&r), "{kind}");
    }
}

#[test]
fn a_needed_field_that_is_missing_is_refused_by_both() {
    for kind in RESOURCE_KINDS {
        let whole = full(kind);
        for name in whole.as_object().unwrap().keys() {
            let mut r = whole.clone();
            r.as_object_mut().unwrap().remove(name);
            assert_eq!(check(&r).is_empty(), schema_admits(&r), "{kind}.{name}");
        }
    }
    let guards = ["creates", "unless", "onlyif"];
    let mut unguarded = full("command");
    unguarded
        .as_object_mut()
        .unwrap()
        .retain(|name, _| !guards.contains(&name.as_str()));
    assert!(!check(&unguarded).is_empty());
    assert!(!schema_admits(&unguarded));
}

/// A read has no guard, and every other command has one.
#[test]
fn a_command_is_a_read_or_has_a_guard_for_both() {
    for (command, good) in [
        (json!({ "run": "uptime", "read": true }), true),
        (json!({ "run": "uptime", "read": false }), false),
        (json!({ "run": "uptime", "creates": "/a" }), true),
        (
            json!({ "run": "uptime", "read": true, "creates": "/a" }),
            false,
        ),
    ] {
        let mut r = command;
        r["id"] = json!("it");
        r["kind"] = json!("command");
        assert_eq!(check(&r).is_empty(), good, "{r}");
        assert_eq!(schema_admits(&r), good, "{r}");
    }
}

#[test]
fn a_wait_an_address_and_a_uid_outside_their_limits_are_refused_by_both() {
    for (kind, name, wrong) in [
        ("pod", "healthy_within", json!(0)),
        ("pod", "healthy_within", json!(301)),
        ("pod", "wait_for", json!({ "seconds": 5 })),
        ("pod", "wait_for", json!({ "containers": "" })),
        (
            "pod",
            "wait_for",
            json!({ "containers": "a", "seconds": 241 }),
        ),
        ("pod", "wait_for", json!({ "containers": "a", "second": 5 })),
        ("pod", "ip", json!("10.89.0")),
        ("pod", "ip", json!("10.89.0.256")),
        ("pod", "ip", json!("10.89.0.05")),
        ("certificate", "container_uid", json!(4_294_967_296_u64)),
    ] {
        let mut r = full(kind);
        r[name] = wrong;
        assert_eq!(check(&r).len(), 1, "{r}");
        assert!(!schema_admits(&r), "{r}");
    }
}

#[test]
fn a_mode_and_a_state_may_still_hold_a_placeholder() {
    let mut r = full("file");
    r["mode"] = json!("0((vars.mode))");
    r["state"] = json!("((vars.state))");
    assert_eq!(check(&r), Vec::<String>::new());
    assert!(schema_admits(&r));
}
