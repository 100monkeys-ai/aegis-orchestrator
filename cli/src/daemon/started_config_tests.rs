// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a member confirms of its configuration once it has started (ADR-061,
//! DEC-61 clauses 2 and 3).

use parking_lot::Mutex;
use serde_json::{json, Value};

use super::StartedConfig;
use aegis_orchestrator_core::domain::cluster::{
    ConfigScope, ConfigSnapshot, ConfigType, MergedConfig, NodeId,
};
use aegis_orchestrator_core::domain::node_config_versions::{
    ConfigVersion, NodeConfigSnapshot, NodeConfigStanding, NodeConfigVersions,
};

/// A node whose newest version is 4, and each version it confirmed.
struct Versions {
    aegis_config: Value,
    confirmed: Mutex<Vec<String>>,
}

impl Versions {
    fn holding(aegis_config: Value) -> Self {
        Self {
            aegis_config,
            confirmed: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl NodeConfigVersions for Versions {
    async fn standing(&self, _: &NodeId) -> anyhow::Result<Option<NodeConfigStanding>> {
        Ok(Some(NodeConfigStanding {
            assigned: NodeConfigSnapshot {
                version: ConfigVersion::new(4).unwrap(),
                aegis_config: self.aegis_config.clone(),
                runtime_registry: json!({}),
                assigned_at: chrono::Utc::now(),
            },
            distributed: false,
            acknowledged: None,
        }))
    }
    async fn record_distributed(&self, _: &NodeId, _: ConfigVersion) -> anyhow::Result<()> {
        unreachable!("a start sends nothing")
    }
    async fn acknowledge(&self, _: &NodeId, version: ConfigVersion) -> anyhow::Result<bool> {
        self.confirmed.lock().push(version.to_string());
        Ok(true)
    }
}

fn layer(scope: ConfigScope, payload: Value) -> ConfigSnapshot {
    ConfigSnapshot {
        scope,
        scope_key: String::new(),
        config_type: ConfigType::AegisConfig,
        payload,
        version: "hash".to_string(),
        updated_at: chrono::Utc::now(),
    }
}

fn merged(payload: Value) -> MergedConfig {
    MergedConfig {
        payload,
        version: "hash".to_string(),
    }
}

fn started() -> StartedConfig {
    let mut started = StartedConfig::default();
    started.took_layers(&[
        layer(ConfigScope::Global, json!({ "a": 1, "b": 1 })),
        layer(ConfigScope::Node, json!({ "b": 2 })),
    ]);
    started.took_runtime_registry(&merged(json!({})));
    started
}

#[tokio::test]
async fn a_node_confirms_the_version_it_started_on() {
    let versions = Versions::holding(json!({ "a": 1, "b": 2 }));
    let confirmed = started().confirm(&versions, &NodeId::new()).await.unwrap();
    assert_eq!(confirmed, ConfigVersion::new(4));
    assert_eq!(*versions.confirmed.lock(), ["4"]);
}

/// A layer changed while the node started: what it runs is not the newest.
#[tokio::test]
async fn a_node_does_not_confirm_a_version_it_did_not_read() {
    let versions = Versions::holding(json!({ "a": 1, "b": 3 }));
    let confirmed = started().confirm(&versions, &NodeId::new()).await.unwrap();
    assert_eq!(confirmed, None);
    assert!(versions.confirmed.lock().is_empty());
}

/// A setting left out, or a catalogue that cannot be read and gives way to
/// the file's: the node runs something other than what is stored.
#[tokio::test]
async fn a_node_that_left_something_out_confirms_nothing() {
    let versions = Versions::holding(json!({}));
    let mut no_layers = StartedConfig::default();
    no_layers.took_runtime_registry(&merged(json!({})));
    let mut no_catalogue = StartedConfig::default();
    no_catalogue.took_layers(&[]);
    no_catalogue.took_runtime_registry(&merged(json!({ "runtime": "docker" })));
    for started in [no_layers, no_catalogue, StartedConfig::default()] {
        let confirmed = started.confirm(&versions, &NodeId::new()).await.unwrap();
        assert_eq!(confirmed, None);
    }
    assert!(versions.confirmed.lock().is_empty());
}
