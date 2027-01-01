// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The sections an orchestrator does not start without: `aegis config
//! generate` writes them and names what stands outside the file, and `aegis
//! config validate` and the daemon's start name every missing one at once
//! (aegis-architecture ITEM-709).

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

/// What the daemon ends its start without.
const AT_START: [&str; 3] = ["spec.platform", "spec.storage", "spec.database"];
const NETWORK_LAYER: &str = "spec.network_layer";

const STARTS: &str = "  platform:
    ca_key: { source: file, path: /var/lib/aegis/platform-ca.key }
    first_certificates: { source: volumes, services: {} }
  storage:
    backend: local_host
  database:
    url: \"env:AEGIS_DATABASE_URL\"
";

const EDGE: &str = "  cluster:
    enabled: true
    role: edge
    controller:
      endpoint: \"https://relay.example.com\"
    edge: {}
";

const RELAY: &str = "  cluster:
    enabled: true
    role: relay-coordinator
    ingress:
      public_endpoint: \"https://relay.example.com\"
";

struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    fn empty() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a directory"),
        }
    }

    /// A node whose configuration has, under `spec`, its identity and `spec`.
    fn new(spec: &str) -> Self {
        let node = Self::empty();
        std::fs::write(
            node.config(),
            format!(
                "apiVersion: 100monkeys.ai/v1\nkind: NodeConfig\nmetadata:\n  name: sections\nspec:\n  node:\n    id: sections\n    type: orchestrator\n{spec}"
            ),
        )
        .expect("the configuration is written");
        node
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("aegis-config.yaml")
    }

    fn aegis(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_aegis"))
            .args(["--log-level", "error"])
            .args(args)
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env("TMPDIR", self.dir.path())
            .env("AEGIS_PID_FILE", self.dir.path().join("aegis.pid"))
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("AEGIS_CONFIG_PATH")
            .env_remove("AEGIS_DATABASE_URL")
            .env_remove("AEGIS_OTLP_ENDPOINT")
            .stdin(Stdio::null())
            .output()
            .expect("aegis runs")
    }

    fn validate(&self) -> Output {
        self.aegis(&["config", "validate"])
    }

    /// Whether `config validate` passes the file, and its answer as JSON.
    fn validate_json(&self) -> (bool, serde_json::Value) {
        let out = self.aegis(&["config", "validate", "--output", "json"]);
        let answer = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}:\n{}", printed(&out)));
        (out.status.success(), answer)
    }
}

fn printed(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_generated_configuration_lacks_no_section() {
    for args in [
        &["config", "generate"][..],
        &["config", "generate", "--examples"][..],
    ] {
        let node = Node::empty();
        let out = node.aegis(args);
        assert!(out.status.success(), "{args:?}: {}", printed(&out));

        let (passes, answer) = node.validate_json();
        assert!(passes, "{args:?}: {answer}");
        assert_eq!(answer["valid"], true, "{args:?}: {answer}");
        assert_eq!(
            answer["missing_sections"],
            serde_json::json!([]),
            "{args:?}: {answer}"
        );
    }
}

#[test]
fn generate_names_what_stands_outside_the_file() {
    let outside = [
        "AEGIS_DATABASE_URL",
        "AEGIS_SEAL_PRIVATE_KEY",
        "runtime-registry.yaml",
        "/var/lib/aegis/platform/temporal-worker",
    ];
    let node = Node::empty();

    let text = printed(&node.aegis(&["config", "generate"]));
    for needed in outside {
        assert!(text.contains(needed), "{needed} is not named:\n{text}");
    }

    let out = node.aegis(&["config", "generate", "--output", "json"]);
    let answer: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}:\n{}", printed(&out)));
    let named = answer["needed_beside_the_file"].to_string();
    for needed in outside {
        assert!(named.contains(needed), "{needed} is not named: {answer}");
    }
}

#[test]
fn validate_names_every_missing_section_at_once_and_refuses_the_file() {
    let node = Node::new("");

    let out = node.validate();
    let text = printed(&out);
    assert!(!out.status.success(), "{text}");
    for section in AT_START.into_iter().chain([NETWORK_LAYER]) {
        assert!(text.contains(section), "{section} is not named:\n{text}");
    }

    let (passes, answer) = node.validate_json();
    assert!(!passes, "{answer}");
    assert_eq!(answer["valid"], false, "{answer}");
    assert_eq!(
        answer["missing_sections"],
        serde_json::json!([
            "spec.platform",
            "spec.storage",
            "spec.database",
            "spec.network_layer"
        ]),
        "{answer}"
    );
}

/// A mistyped section is a missing one: both are said.
#[test]
fn a_refused_file_still_has_its_unread_keys_named() {
    let text = printed(&Node::new("  databse: {}\n").validate());
    for named in ["spec.databse", "spec.database"] {
        assert!(text.contains(named), "{named} is not named:\n{text}");
    }
}

/// An orchestrator starts without a network layer, and refuses every agent.
#[test]
fn a_missing_network_layer_is_named_and_the_file_passes() {
    let node = Node::new(STARTS);

    let out = node.validate();
    let text = printed(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains(NETWORK_LAYER), "{text}");

    let (passes, answer) = node.validate_json();
    assert!(passes, "{answer}");
    assert_eq!(answer["valid"], true, "{answer}");
    assert_eq!(
        answer["missing_sections"],
        serde_json::json!([NETWORK_LAYER]),
        "{answer}"
    );
}

#[test]
fn an_edge_daemon_and_a_relay_coordinator_lack_none_of_them() {
    for spec in [EDGE, RELAY] {
        let node = Node::new(spec);
        let (passes, answer) = node.validate_json();
        assert!(passes, "{spec}{answer}");
        assert_eq!(answer["valid"], true, "{spec}{answer}");
        assert_eq!(
            answer["missing_sections"],
            serde_json::json!([]),
            "{spec}{answer}"
        );
    }
}

#[test]
fn the_daemons_start_names_every_missing_section_at_once() {
    let out = Node::new("").aegis(&["--config", "aegis-config.yaml", "--daemon"]);
    let log = printed(&out);
    assert!(!out.status.success(), "{log}");
    for section in AT_START {
        assert!(log.contains(section), "{section} is not named:\n{log}");
    }
}
