// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A layer holds only what it sets: a part of a block fits, and a wrong type
//! or a name nobody reads does not, wherever it stands.

use serde_json::{json, Value};

use super::{check, schema, FieldChange, LayerChange};
use crate::domain::cluster::ConfigType;
use crate::domain::node_config::NodeConfigSpec;

fn path(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn change(set: &[(&[&str], Value)], unset: &[&[&str]]) -> LayerChange {
    LayerChange {
        set: set
            .iter()
            .map(|(names, value)| FieldChange {
                path: path(names),
                value: value.clone(),
            })
            .collect(),
        unset: unset.iter().map(|names| path(names)).collect(),
    }
}

#[test]
fn a_change_of_one_field_leaves_the_others_as_they_are() {
    let held = json!({
        "runtime": { "nfs_port": 2050, "bootstrap_script": "own.py" },
        "deploy_builtins": true,
    });
    let changed = change(&[(&["runtime", "nfs_port"], json!(2051))], &[])
        .applied_to(&held)
        .expect("the change applies");
    assert_eq!(
        changed,
        json!({
            "runtime": { "nfs_port": 2051, "bootstrap_script": "own.py" },
            "deploy_builtins": true,
        })
    );
}

/// An empty block left behind would switch an optional block on with its
/// defaults, so it goes with its last field.
#[test]
fn a_field_taken_out_takes_the_block_it_empties_with_it() {
    let held = json!({ "seal": { "token_ttl_seconds": 60 }, "deploy_builtins": true });
    let changed = change(&[], &[&["seal", "token_ttl_seconds"]])
        .applied_to(&held)
        .expect("the change applies");
    assert_eq!(changed, json!({ "deploy_builtins": true }));
    for absent in [&["network", "port"][..], &["deploy_builtins", "port"]] {
        let unchanged = change(&[], &[absent]).applied_to(&held);
        assert_eq!(unchanged.as_ref(), Ok(&held), "{absent:?}");
    }
}

/// A version such as `3.12` is one name.
#[test]
fn a_first_field_makes_the_blocks_around_it() {
    let image = [
        "runtime-registry",
        "spec",
        "runtimes",
        "python",
        "3.12",
        "image",
    ];
    let changed = change(&[(&image, json!("python:3.12-slim"))], &[])
        .applied_to(&json!({}))
        .expect("the change applies");
    assert_eq!(
        changed,
        json!({ "runtime-registry": { "spec": { "runtimes": {
            "python": { "3.12": { "image": "python:3.12-slim" } },
        } } } })
    );
    assert_eq!(check(&ConfigType::RuntimeRegistry, &changed), Ok(()));
}

#[test]
fn a_change_that_names_no_field_is_refused() {
    let held = json!({ "deploy_builtins": true });
    for refused in [
        change(&[(&[], json!({}))], &[]),
        change(&[], &[&[]]),
        change(&[(&["deploy_builtins", "port"], json!(1))], &[]),
    ] {
        assert!(refused.applied_to(&held).is_err(), "{refused:?}");
    }
}

#[test]
fn a_value_that_does_not_fit_is_refused_by_its_place_and_not_repeated() {
    use ConfigType::{AegisConfig, RuntimeRegistry};
    for (config_type, layer, place) in [
        (
            AegisConfig,
            json!({ "runtime": { "nfs_port": "cornerstone" } }),
            "/runtime/nfs_port",
        ),
        (
            AegisConfig,
            json!({ "runtime": { "nfs_port": 70000 } }),
            "/runtime/nfs_port",
        ),
        (
            AegisConfig,
            json!({ "runtime": { "nfs_prt": 2049 } }),
            "nfs_prt",
        ),
        // A block that may be left out.
        (
            AegisConfig,
            json!({ "network": { "port": "cornerstone" } }),
            "/network/port",
        ),
        // A choice of words.
        (
            AegisConfig,
            json!({ "cluster": { "role": "cornerstone" } }),
            "/cluster/role",
        ),
        // A list is replaced whole, so each of its entries is whole.
        (
            AegisConfig,
            json!({ "llm_providers": [{ "name": "cornerstone" }] }),
            "endpoint",
        ),
        (
            AegisConfig,
            json!({ "llm": { "model": "cornerstone" } }),
            "llm",
        ),
        (RuntimeRegistry, json!({ "runtimes": {} }), "runtimes"),
        (
            RuntimeRegistry,
            json!({ "runtime-registry": { "spec": { "runtimes": {
                "python": { "3.12": { "image": 5 } },
            } } } }),
            "/runtime-registry/spec/runtimes/python/3.12/image",
        ),
    ] {
        let faults = check(&config_type, &layer).expect_err("the layer does not fit");
        let told = faults.join("; ");
        assert!(told.contains(place), "{layer}: {told}");
        assert!(!told.contains("cornerstone"), "{layer}: {told}");
    }
}

#[test]
fn a_part_of_the_configuration_fits() {
    for layer in [
        json!({}),
        json!({ "security_contexts": null }),
        json!({ "network": { "port": 8089 } }),
        json!({ "database": { "url": "env:AEGIS_DATABASE_URL" } }),
        json!({ "cluster": { "role": "relay-coordinator", "heartbeat_interval_secs": 10 } }),
        json!({ "platform": { "ca_key": { "source": "file", "path": "/data/ca.pem" } } }),
        json!({ "network_layer": { "attach": { "container": { "container": "aegis" } } } }),
        json!({ "security_contexts": [{
            "name": "open",
            "capabilities": [{
                "tool_pattern": "cmd.run",
                "subcommand_allowlist": { "npm": ["install"] },
            }],
            "network": { "max_egress": "any" },
        }] }),
        json!({ "security_contexts": [{
            "name": "narrow",
            "network": { "max_egress": [
                { "host": "example.com", "ports": [443], "protocol": "tls" },
            ] },
        }] }),
        json!({ "seal_gateway": { "remote_servers": [
            "github",
            { "name": "carbon-forge", "grounding_tool": "cortex.ground" },
        ] } }),
        json!({ "harness": { "profiles": [{
            "name": "own",
            "image": "ghcr.io/acme/own:1",
            "command": ["own", "{task}"],
            "task": { "via": "argument" },
            "usage": "claude_json",
        }] } }),
    ] {
        assert_eq!(check(&ConfigType::AegisConfig, &layer), Ok(()), "{layer}");
    }
}

/// What a node writes of its own configuration is what the schema admits.
#[test]
fn what_a_node_reads_and_writes_fits() {
    let spec = serde_json::to_value(NodeConfigSpec::default()).expect("the spec is written");
    assert_eq!(check(&ConfigType::AegisConfig, &spec), Ok(()));

    let shipped: Value = serde_yaml::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../cli/templates/stack/runtime-registry.yaml"
    )))
    .expect("the shipped registry reads");
    let layer = json!({ "runtime-registry": shipped });
    assert_eq!(check(&ConfigType::RuntimeRegistry, &layer), Ok(()));
}

/// A form is made from the schema alone: nothing in it points elsewhere, and
/// its texts are for the operator who reads them.
#[test]
fn the_schema_serves_a_form_as_it_is() {
    for config_type in [ConfigType::AegisConfig, ConfigType::RuntimeRegistry] {
        let text = schema(&config_type).to_string();
        for absent in ["$ref", "ADR-", "ITEM-", "DEC-"] {
            assert!(!text.contains(absent), "{config_type}: {absent}");
        }
    }
    let port = &schema(&ConfigType::AegisConfig)["properties"]["runtime"]["properties"]["nfs_port"];
    assert_eq!(port["type"], "integer", "{port}");
    assert_eq!(port["maximum"], 65535, "{port}");
    assert_eq!(port["default"], 2049, "{port}");
    let role = &schema(&ConfigType::AegisConfig)["properties"]["cluster"]["properties"]["role"];
    assert!(
        role["enum"]
            .as_array()
            .is_some_and(|words| words.contains(&json!("edge"))),
        "{role}"
    );
}
