// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The remote server a run's tree lives on is the node's to name
//!
//! A workflow run's tree lives on a Carbon Forge the node reaches through
//! the SEAL gateway (AEGIS ADR-147). Which of the node's remote servers that
//! is, and what a person reads it as, is the operator's configuration, never
//! a name the code knows: `spec.trees.server` names the
//! `seal_gateway.remote_servers` entry, and an entry's `display_name` is the
//! name a refusal reads it by.
//!
//! | Setting | Test |
//! |---|---|
//! | `spec.trees.server` is kept | `spec_trees_server_is_kept_as_configured` |
//! | `display_name` is kept | `a_remote_server_entry_keeps_its_display_name` |

use aegis_orchestrator_core::domain::node_config::{NodeConfigManifest, SealGatewayConfig};

#[test]
fn spec_trees_server_is_kept_as_configured() {
    let mut manifest = serde_yaml::to_value(NodeConfigManifest::default()).unwrap();
    let mut trees = serde_yaml::Mapping::new();
    trees.insert("server".into(), "acme-forge".into());
    manifest["spec"]
        .as_mapping_mut()
        .expect("the manifest has a spec")
        .insert("trees".into(), serde_yaml::Value::Mapping(trees));

    let parsed: NodeConfigManifest = serde_yaml::from_value(manifest)
        .expect("a node configuration naming spec.trees.server parses");

    let written = serde_yaml::to_value(&parsed).unwrap();
    assert_eq!(
        written["spec"]["trees"]["server"].as_str(),
        Some("acme-forge"),
        "spec.trees.server was not kept: the node could not name the server its trees live on"
    );
}

#[test]
fn a_remote_server_entry_keeps_its_display_name() {
    let parsed = serde_yaml::from_str::<SealGatewayConfig>(
        "url: https://aegis-seal-gateway:50055\n\
         remote_servers:\n\
         \x20 - name: acme-forge\n\
         \x20   grounding_tool: cortex.ground\n\
         \x20   display_name: Acme Forge\n",
    );
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(e) => panic!("a remote server entry naming its display_name was refused: {e}"),
    };

    let written = serde_yaml::to_value(&parsed).unwrap();
    assert_eq!(
        written["remote_servers"][0]["display_name"].as_str(),
        Some("Acme Forge"),
        "the entry's display_name was not kept: {written:?}"
    );
}
