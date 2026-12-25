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
//! | a webhook to a listed host, on another scheme or port | `a_listed_webhook_keeps_its_exact_host_scheme_and_port` |
//! | a webhook on a workflow's Agent state | `a_states_webhook_is_kept_for_the_agent_the_state_runs` |
//! | a webhook to a host that was not listed | `an_unlisted_webhook_gains_no_rule` |
//! | a webhook to a listed address | `a_webhook_to_an_address_is_reported_because_no_rule_can_name_it` |
//! | a manifest already rewritten | `a_rewritten_manifest_is_left_as_it_is` |

use aegis_orchestrator_core::domain::agent::AgentManifest;
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::infrastructure::repositories::agent_network_migration::{
    rewrite_manifest, rewrite_manifest_with, state_webhooks,
};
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
    for (sentence, entry) in
        done.unmapped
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

/// [`stored`], with a webhook to `url` as its output handler.
fn stored_with_webhook(network: Value, url: &str) -> Value {
    let mut manifest = stored(network);
    manifest["spec"]["output_handler"] = json!({"type": "webhook", "url": url});
    manifest
}

/// The old list held a webhook to its host alone, under any mode, on any
/// scheme and port, and a wildcard at any depth (zaru ITEM-1473). What it
/// admitted is still admitted: that host, scheme and port, and no more.
#[test]
fn a_listed_webhook_keeps_its_exact_host_scheme_and_port() {
    let tls = |host: &str, port: u16| json!({"host": host, "ports": [port], "protocol": "tls"});
    let http = |host: &str, port: u16| json!({"host": host, "ports": [port], "protocol": "http"});
    for (network, url, egress) in [
        (
            json!({"allowlist": ["hooks.example.com"]}),
            "http://hooks.example.com/aegis",
            vec![tls("hooks.example.com", 443), http("hooks.example.com", 80)],
        ),
        (
            json!({"allowlist": ["hooks.example.com"]}),
            "https://Hooks.example.com:8443/aegis",
            vec![
                tls("hooks.example.com", 443),
                tls("hooks.example.com", 8443),
            ],
        ),
        (
            json!({"allowlist": ["*.example.com"]}),
            "https://a.b.example.com/aegis",
            vec![tls("*.example.com", 443), tls("a.b.example.com", 443)],
        ),
        (
            json!({"mode": "none", "allowlist": ["hooks.example.com"]}),
            "https://hooks.example.com/aegis",
            vec![tls("hooks.example.com", 443)],
        ),
        // Its host's own rule already admits it, so nothing is added.
        (
            json!({"allowlist": ["hooks.example.com"]}),
            "https://hooks.example.com/aegis",
            vec![tls("hooks.example.com", 443)],
        ),
    ] {
        let mut manifest = stored_with_webhook(network.clone(), url);
        assert!(rewrite_manifest(&mut manifest).changed);
        let expected: NetworkPolicy = serde_json::from_value(json!({"egress": egress})).unwrap();
        assert_eq!(policy_of(&manifest), expected, "{url} under {network}");
    }
}

/// A webhook on a workflow's Agent state is held to the state's agent, so
/// that agent keeps the rule. No other state kind names one agent.
#[test]
fn a_states_webhook_is_kept_for_the_agent_the_state_runs() {
    let hook = json!({"type": "webhook", "url": "http://hooks.example.com/aegis"});
    let workflow = json!({"spec": {"states": {
        "REPORT": {"kind": "Agent", "agent": "d10-fixture", "output_handler": hook},
        "FORMAT": {
            "kind": "Agent",
            "agent": "other",
            "output_handler": {"type": "agent", "agent_id": "formatter"}
        },
        "BUILD": {"kind": "ContainerRun", "output_handler": hook}
    }}});
    let declared = state_webhooks(&workflow);
    assert_eq!(
        declared,
        vec![(
            "d10-fixture".to_string(),
            "http://hooks.example.com/aegis".to_string()
        )]
    );
    let urls: Vec<String> = declared.into_iter().map(|(_, url)| url).collect();
    let mut manifest = stored(json!({"allowlist": ["hooks.example.com"]}));
    let done = rewrite_manifest_with(&mut manifest, &urls);
    assert_eq!(done.webhooks, vec!["http://hooks.example.com:80"]);
    assert_eq!(policy_of(&manifest).egress.len(), 2);
}

#[test]
fn an_unlisted_webhook_gains_no_rule() {
    for network in [
        json!({"mode": "allow"}),
        json!({"allowlist": ["other.example.com"]}),
        json!({"allowlist": ["*.hooks.example.com"]}),
    ] {
        let url = "http://hooks.example.com:8080/aegis";
        let mut with = stored_with_webhook(network.clone(), url);
        let done = rewrite_manifest(&mut with);
        let mut without = stored(network.clone());
        rewrite_manifest(&mut without);
        assert_eq!(policy_of(&with), policy_of(&without), "{network}");
        assert!(
            done.unmapped
                .iter()
                .any(|sentence| sentence.contains("hooks.example.com")),
            "{network}: the refused webhook is not reported: {:?}",
            done.unmapped
        );
        // The report says only that it is refused.
        assert!(
            !done.unmapped.iter().any(|line| line.contains("before")),
            "{network}: the report speaks of an earlier time: {:?}",
            done.unmapped
        );
    }
}

#[test]
fn a_webhook_to_an_address_is_reported_because_no_rule_can_name_it() {
    let mut manifest = stored_with_webhook(
        json!({"allowlist": ["93.184.215.14"]}),
        "https://user:hunter2@93.184.215.14/aegis?token=hunter2",
    );
    let done = rewrite_manifest(&mut manifest);
    assert_eq!(policy_of(&manifest), NetworkPolicy::deny_all());
    assert!(
        done.unmapped
            .iter()
            .any(|sentence| sentence.starts_with("its webhook to 93.184.215.14")),
        "{:?}",
        done.unmapped
    );
    assert!(!format!("{done:?}").contains("hunter2"), "{done:?}");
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
