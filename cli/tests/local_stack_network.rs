// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stack `aegis init` writes with its defaults: the runtime listens where
//! the stack's other containers and the published ports reach it, and the CLI
//! on the host still calls it on the loopback (aegis-architecture ITEM-710).
//!
//! One test in a file of its own: it sets variables of its process.

use std::path::Path;

use aegis_orchestrator::commands::init::components::{LlmChoice, SelectedComponents};
use aegis_orchestrator::commands::init::configure::ConfigWizard;
use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;

const COMPOSE: &str = include_str!("../templates/stack/docker-compose.yml");

/// The variables that change where a daemon listens.
const BIND_VARIABLES: [&str; 3] = [
    "AEGIS_HOST",
    "AEGIS_PORT",
    "AEGIS_NETWORK_ALLOW_INSECURE_BIND",
];

fn load(config: &Path) -> NodeConfigManifest {
    NodeConfigManifest::load_or_default(Some(config.to_path_buf()))
        .expect("the written configuration loads")
}

#[test]
fn the_default_stacks_runtime_is_reached_from_outside_its_container() {
    let dir = tempfile::tempdir().expect("a directory");
    // What `aegis init --yes` selects.
    let components = SelectedComponents {
        temporal: true,
        storage: false,
        seal_gateway: false,
        ollama_llm: true,
        observability: false,
        llm: LlmChoice::Ollama,
    };
    ConfigWizard::new(true, dir.path().to_path_buf(), None)
        .configure("test-tag", &components, COMPOSE, "", "")
        .expect("the stack is written");
    let config = dir.path().join("aegis-config.yaml");
    let compose: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(dir.path().join("docker-compose.yml"))
            .expect("the compose file is written"),
    )
    .expect("the compose file parses");
    let runtime = &compose["services"]["aegis-runtime"];

    // On the host, `aegis` reads the same file for the address it calls.
    for name in BIND_VARIABLES {
        std::env::remove_var(name);
    }
    let on_the_host = load(&config).spec.network.expect("spec.network");
    assert_eq!(on_the_host.bind_address, "127.0.0.1");

    // In the container, with the environment the compose file gives it.
    for entry in runtime["environment"].as_sequence().expect("a list") {
        let (name, value) = entry
            .as_str()
            .and_then(|entry| entry.split_once('='))
            .expect("NAME=value");
        if BIND_VARIABLES.contains(&name) {
            std::env::set_var(name, value);
        }
    }
    let in_the_container = load(&config);
    for name in BIND_VARIABLES {
        std::env::remove_var(name);
    }
    in_the_container
        .validate()
        .expect("the runtime starts with this configuration");
    let network = in_the_container.spec.network.expect("spec.network");
    assert_eq!(
        network.bind_address, "0.0.0.0",
        "the runtime listens on its container's loopback alone"
    );
    let metrics = in_the_container
        .spec
        .observability
        .and_then(|observability| observability.metrics)
        .expect("metrics are on by default");
    assert_eq!(metrics.bind_address, "0.0.0.0");

    // And each port of it that is published is on the host's loopback only.
    let ports: Vec<&str> = runtime["ports"]
        .as_sequence()
        .expect("a list")
        .iter()
        .filter_map(|port| port.as_str())
        .collect();
    for listening in [network.port, network.grpc_port, metrics.port] {
        let published = format!("127.0.0.1:{listening}:{listening}");
        assert!(
            ports.contains(&published.as_str()),
            "{published}: {ports:?}"
        );
    }
    assert!(
        ports.iter().all(|port| port.starts_with("127.0.0.1:")),
        "{ports:?}"
    );
}
