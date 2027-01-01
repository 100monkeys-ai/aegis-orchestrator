// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What of a node's configuration file leaves the node (AEGIS ADR-073 section
//! 5b): the settings known to hold no secret, and no other value.

use chrono::{DateTime, Utc};
use serde_yaml::Value;

use super::local_config::{LocalConfig, HIDDEN};
use super::node_config::NodeConfigManifest;

const CANARY: &str = "Mk7canary";
/// The same, where the file has a number.
const NUMBER: &str = "7391846250";

fn at() -> DateTime<Utc> {
    "2026-12-31T10:00:00Z".parse().unwrap()
}

fn shown(file: &str) -> String {
    LocalConfig::of_file(file, at()).content().to_string()
}

fn read(content: &str) -> Value {
    serde_yaml::from_str(content).unwrap_or_else(|e| panic!("{e}: {content}"))
}

/// A secret stays on the node wherever the file has it: under a field that
/// says so, under one that says nothing, in an address, in a list, in a
/// comment, in a name that is none.
#[test]
fn a_secret_stays_on_the_node_wherever_the_file_has_it() {
    let file = format!(
        r#"# {CANARY}
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: worker-7
  labels:
    note: {CANARY}
    code: {NUMBER}
spec:
  note: {CANARY}   # {CANARY}
  pin: {NUMBER}
  more: [{CANARY}, {{deep: {CANARY}}}]
  tagged: !{CANARY} {CANARY}
  "https://{CANARY}@h.example": 1
  node.id: {CANARY}
  block: |
    {CANARY}
  node:
    id: 7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b
    region: {{inside: {CANARY}}}
  llm_providers:
    - name: openai
      api_key: {CANARY}
      headers: {{x-team: {CANARY}}}
      endpoint: https://api.example/v1/{CANARY}?k={CANARY}#{CANARY}
  database:
    url: postgres://aegis:{CANARY}@db.internal:5432/{CANARY}?password={CANARY}
  temporal:
    address: {CANARY}
  observability:
    logging:
      otlp_headers: {{x-scope: {CANARY}}}
  storage:
    opendal:
      options: {{root: {CANARY}}}
  cluster:
    peers: ["u:{CANARY}@peer.internal:50056"]
"#
    );
    assert!(file.matches(CANARY).count() > 20, "the file holds it");
    let content = shown(&file);
    assert!(!content.contains(CANARY), "{content}");
    assert!(!content.contains(NUMBER), "{content}");

    let content = read(&content);
    assert_eq!(content["metadata"]["name"], "worker-7");
    assert_eq!(content["metadata"]["labels"]["note"], HIDDEN);
    assert_eq!(content["spec"]["pin"], HIDDEN);
    let provider = &content["spec"]["llm_providers"][0];
    assert_eq!(provider["name"], "openai");
    assert_eq!(provider["api_key"], HIDDEN);
    assert_eq!(provider["endpoint"], "https://api.example");
    assert_eq!(
        content["spec"]["database"]["url"],
        "postgres://db.internal:5432"
    );
    assert_eq!(content["spec"]["temporal"]["address"], HIDDEN);
}

/// A text that is no plain setting is hidden under a listed field too.
#[test]
fn a_listed_field_shows_no_text_that_is_not_a_plain_setting() {
    let key = "-----BEGIN PRIVATE KEY-----\\nMk7";
    for value in [key, "u:p@host", "https://h.example/Mk7", &"a".repeat(300)] {
        let content = shown(&format!("spec: {{node: {{region: \"{value}\"}}}}"));
        assert_eq!(read(&content)["spec"]["node"]["region"], HIDDEN, "{value}");
    }
}

/// What an operator looks for is there: switches, numbers, names, and where
/// the node connects to.
#[test]
fn the_settings_of_a_node_are_shown() {
    let file = r#"
spec:
  node: {id: 7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b, type: hybrid, region: eu-1, tags: [gpu]}
  network: {bind_address: 0.0.0.0, port: 8088, grpc_port: 50051}
  temporal: {address: "temporal:7233", namespace: default}
  deploy_builtins: true
  image_tag: null
  cluster:
    enabled: false
    role: hybrid
    membership: {lease_ttl_secs: 15}
"#;
    assert_eq!(read(&shown(file)), read(file));
}

/// A reference holds no secret, but its name or path stays on the node; that
/// there is one is told.
#[test]
fn a_reference_is_told_without_its_name() {
    let content = shown(
        "spec: {database: {url: \"env:AEGIS_DB\"}, cortex: {api_key: \"secret:aegis/cortex#key\"}}",
    );
    assert!(!content.contains("AEGIS_DB"), "{content}");
    assert!(!content.contains("aegis/cortex"), "{content}");
    let content = read(&content);
    assert_eq!(content["spec"]["database"]["url"], "[FROM THE ENVIRONMENT]");
    assert_eq!(
        content["spec"]["cortex"]["api_key"],
        "[FROM THE SECRET STORE]"
    );
}

/// Two names that are hidden stay two entries.
#[test]
fn names_that_are_hidden_do_not_take_each_others_place() {
    let content = shown("spec: {\"a b\": true, \"c d\": false}");
    assert_eq!(
        read(&content)["spec"].as_mapping().unwrap().len(),
        2,
        "{content}"
    );
}

/// A file that cannot be read is not quoted.
#[test]
fn a_file_that_is_no_yaml_is_hidden_whole() {
    let content = shown(&format!("spec: [{CANARY}"));
    assert!(!content.contains(CANARY), "{content}");
    assert!(content.contains(HIDDEN), "{content}");
}

/// The daemon keeps the file it started with, cleaned, and when it read it.
/// What is written to the file later is not what the node runs.
#[test]
fn a_node_keeps_the_file_it_started_with() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aegis-config.yaml");
    let mut config = NodeConfigManifest::default();
    config.spec.node.region = Some("eu-1".to_string());
    config.to_yaml_file(&path).unwrap();

    let before = Utc::now();
    let (loaded, file) = NodeConfigManifest::load_with_local_config(Some(path.clone())).unwrap();
    std::fs::write(&path, "spec: {}").unwrap();

    assert_eq!(loaded.spec.node.region.as_deref(), Some("eu-1"));
    let file = file.expect("the node has a file");
    assert_eq!(
        read(file.content())["spec"]["node"]["region"],
        "eu-1",
        "{}",
        file.content()
    );
    assert!(file.loaded_at() >= before && file.loaded_at() <= Utc::now());
}
