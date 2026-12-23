// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D10: a stored agent's `{mode, allowlist, denylist}` moves
//! forward to a network policy, on fixture manifests.
//!
//! | Stored | Test |
//! |---|---|
//! | the default, `mode: allow` with no list | `the_default_and_none_become_no_block` |
//! | `mode: none`, `mode: deny` | `the_default_and_none_become_no_block` |
//! | an allowlist | `an_allowlist_becomes_tls_rules_on_443` |
//! | an entry no rule can name | `an_entry_no_rule_can_name_is_left_out_and_reported` |
//! | lists that were not in force | `lists_that_admitted_nothing_are_reported_and_admit_nothing` |
//! | a manifest already rewritten | `a_rewritten_manifest_is_left_as_it_is` |

use aegis_orchestrator_core::domain::agent::AgentManifest;
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::infrastructure::repositories::agent_network_migration::rewrite_manifest;
use serde_json::{json, Value};

/// A stored agent's `manifest_json` with `network` as its network block.
fn stored(network: Value) -> Value {
    json!({
        "apiVersion": "100monkeys.ai/v1",
        "kind": "Agent",
        "metadata": {"name": "d10-fixture", "version": "1.0.0"},
        "spec": {
            "runtime": {"language": "python", "version": "3.11"},
            "security": {
                "network": network,
                "filesystem": {"read": ["/workspace"], "write": []},
                "resources": {"cpu": 500, "memory": "256Mi", "disk": "1Gi"}
            }
        }
    })
}

/// The policy the rewritten manifest reads with.
fn policy_of(manifest: &Value) -> NetworkPolicy {
    let manifest: AgentManifest =
        serde_json::from_value(manifest.clone()).expect("the rewritten manifest reads");
    manifest.spec.security.expect("its security block").network
}

#[test]
fn the_default_and_none_become_no_block() {
    for old in [
        json!({"mode": "allow"}),
        json!({"mode": "allow", "allowlist": []}),
        json!({"mode": "none"}),
        json!({"mode": "deny"}),
    ] {
        let mut manifest = stored(old.clone());
        let done = rewrite_manifest(&mut manifest);
        assert!(done.changed, "{old} was left");
        assert!(
            done.hosts.is_empty() && done.unmapped.is_empty(),
            "{done:?}"
        );
        assert_eq!(manifest.pointer("/spec/security/network"), None);
        assert_eq!(policy_of(&manifest), NetworkPolicy::deny_all());
    }
}

#[test]
fn an_allowlist_becomes_tls_rules_on_443() {
    let mut manifest = stored(json!({
        "mode": "allow",
        "allowlist": ["PyPI.org", "*.githubusercontent.com", "pypi.org"]
    }));
    let done = rewrite_manifest(&mut manifest);
    assert!(done.changed);
    assert!(done.unmapped.is_empty(), "{:?}", done.unmapped);
    assert_eq!(done.hosts, vec!["pypi.org", "*.githubusercontent.com"]);
    let expected: NetworkPolicy = serde_json::from_value(json!({"egress": [
        {"host": "pypi.org", "ports": [443], "protocol": "tls"},
        {"host": "*.githubusercontent.com", "ports": [443], "protocol": "tls"}
    ]}))
    .unwrap();
    assert_eq!(policy_of(&manifest), expected);
}

#[test]
fn an_entry_no_rule_can_name_is_left_out_and_reported() {
    let mut manifest = stored(json!({
        "allowlist": ["*", "10.0.0.5", "https://pypi.org/simple", "pypi.org"]
    }));
    let done = rewrite_manifest(&mut manifest);
    assert_eq!(done.hosts, vec!["pypi.org"]);
    assert_eq!(done.unmapped.len(), 3, "{:?}", done.unmapped);
    for (sentence, entry) in done
        .unmapped
        .iter()
        .zip(["\"*\"", "\"10.0.0.5\"", "\"https://pypi.org/simple\""])
    {
        assert!(sentence.contains(entry), "{sentence} does not name {entry}");
    }
    assert_eq!(policy_of(&manifest).egress.len(), 1);
}

#[test]
fn lists_that_admitted_nothing_are_reported_and_admit_nothing() {
    let mut manifest = stored(json!({
        "mode": "deny",
        "allowlist": ["pypi.org"],
        "denylist": ["example.com"]
    }));
    let done = rewrite_manifest(&mut manifest);
    assert!(done.changed && done.hosts.is_empty());
    assert_eq!(done.unmapped.len(), 2, "{:?}", done.unmapped);
    assert_eq!(policy_of(&manifest), NetworkPolicy::deny_all());
}

#[test]
fn a_rewritten_manifest_is_left_as_it_is() {
    let mut manifest = stored(json!({"allowlist": ["pypi.org"]}));
    assert!(rewrite_manifest(&mut manifest).changed);
    let once = manifest.clone();
    assert!(!rewrite_manifest(&mut manifest).changed);
    assert_eq!(manifest, once);
    // An agent with no security block has nothing to rewrite.
    let mut plain = json!({"spec": {"runtime": {"language": "python", "version": "3.11"}}});
    assert!(!rewrite_manifest(&mut plain).changed);
}
