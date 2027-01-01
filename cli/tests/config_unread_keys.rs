// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A key of the configuration file that nothing reads is named, by its path
//! and never with its value, when the daemon starts and by `aegis config
//! validate`.

use std::process::{Command, Output, Stdio};

/// What stands under a mistyped key and must be printed nowhere.
const VALUE: &str = "hunter2-sentinel";

struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    /// A node whose configuration has `api_version` and, under `spec`, its
    /// identity and `spec`.
    fn new(api_version: &str, spec: &str) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        std::fs::write(
            dir.path().join("aegis-config.yaml"),
            format!(
                "apiVersion: {api_version}\nkind: NodeConfig\nmetadata:\n  name: unread-keys\nspec:\n  node:\n    id: unread-keys\n    type: orchestrator\n{spec}"
            ),
        )
        .expect("the configuration is written");
        Self { dir }
    }

    fn aegis(&self, args: &[&str], log_level: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_aegis"))
            .arg("--config")
            .arg(self.dir.path().join("aegis-config.yaml"))
            .args(["--log-level", log_level])
            .args(args)
            .env("HOME", self.dir.path())
            .env("TMPDIR", self.dir.path())
            .env("AEGIS_PID_FILE", self.dir.path().join("aegis.pid"))
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("AEGIS_OTLP_ENDPOINT")
            .stdin(Stdio::null())
            .output()
            .expect("aegis runs")
    }
}

fn printed(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// What an orchestrator needs beside `spec.storage`.
const NEEDED: &str = "  platform:
    ca_key: { source: file, path: /var/lib/aegis/platform-ca.key }
    first_certificates: { source: volumes, services: {} }
  database:
    url: \"env:AEGIS_DATABASE_URL\"
  network_layer:
    subnet_pool: 172.30.0.0/16
    attach: { sidecar: { run_root: /var/lib/aegis/nal } }
";

fn mistyped() -> String {
    format!(
        "  storage:\n    backend: local_host\n    fuse_daemon_address: {VALUE}\n  databse:\n    url: {VALUE}\n{NEEDED}"
    )
}

/// Known keys only: some null, some empty, some written at their default.
const KNOWN: &str = "  registry_credentials: []
  runtime:
    container_socket_path: null
    nfs_port: 2049
  network: null
  storage:
    backend: local_host
    nfs_port: null
    local_host: null
  cluster:
    enabled: false
    peers: []
    edge:
      tenant_id: null
      runner: false
      capabilities:
        custom_labels: {}
  oauth_providers: []
  vault:
    client_secret_clients: []
";

/// The daemon reads this configuration and then refuses it, its `apiVersion`
/// being none, so it logs its first lines and ends.
#[test]
fn the_daemons_start_names_each_key_that_nothing_reads() {
    let log = printed(&Node::new("none", &mistyped()).aegis(&["--daemon"], "warn"));
    for key in ["spec.storage.fuse_daemon_address", "spec.databse"] {
        assert!(log.contains(key), "{key} is not named:\n{log}");
    }
    assert!(!log.contains(VALUE), "a value is printed:\n{log}");
    assert!(!log.contains("spec.storage.backend"), "{log}");
}

#[test]
fn validate_names_each_key_that_nothing_reads_and_passes() {
    let node = Node::new("100monkeys.ai/v1", &mistyped());

    let out = node.aegis(&["config", "validate"], "error");
    let text = printed(&out);
    assert!(out.status.success(), "{text}");
    for key in ["spec.storage.fuse_daemon_address", "spec.databse"] {
        assert!(text.contains(key), "{key} is not named:\n{text}");
    }
    assert!(!text.contains(VALUE), "a value is printed:\n{text}");

    let out = node.aegis(&["config", "validate", "--output", "json"], "error");
    let answer: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}:\n{}", printed(&out)));
    assert_eq!(answer["valid"], true, "{answer}");
    assert_eq!(
        answer["unread_keys"],
        serde_json::json!(["spec.storage.fuse_daemon_address", "spec.databse"]),
        "{answer}"
    );
}

#[test]
fn a_file_of_known_keys_has_none_named() {
    let known = format!("{KNOWN}{NEEDED}");
    let node = Node::new("100monkeys.ai/v1", &known);
    let out = node.aegis(&["config", "validate", "--output", "json"], "error");
    let answer: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}:\n{}", printed(&out)));
    assert_eq!(answer["unread_keys"], serde_json::json!([]), "{answer}");

    let log = printed(&Node::new("none", &known).aegis(&["--daemon"], "warn"));
    assert!(!log.contains("changes nothing"), "{log}");
}
