// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a member of the cluster confirms of its configuration (ADR-061,
//! DEC-61 clauses 2 and 3).
//!
//! The daemon reads the configuration layers stored for it while it starts.
//! Once it listens it confirms the version they are, in the node registry. It
//! confirms nothing when it left a setting out, could not read a layer, or
//! when a layer changed while it started: it then runs something other than
//! the newest version, and its state says so.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use aegis_orchestrator_core::domain::cluster::{ConfigSnapshot, MergedConfig, NodeId};
use aegis_orchestrator_core::domain::node_config_versions::{
    merge_layer, ConfigVersion, NodeConfigVersions,
};
use aegis_orchestrator_core::domain::runtime_registry::StandardRuntimeRegistry;

/// How often, and how far apart, a confirmation is tried.
const TRIES: u32 = 5;
const BETWEEN_TRIES: Duration = Duration::from_secs(5);

/// The stored configuration this start took up, each kind merged; `None` for
/// one it did not take up whole.
#[derive(Default)]
pub(crate) struct StartedConfig {
    aegis_config: Option<Value>,
    runtime_registry: Option<Value>,
}

impl StartedConfig {
    /// Every setting of these layers, in their order, is in force.
    pub(crate) fn took_layers(&mut self, layers: &[ConfigSnapshot]) {
        let mut merged = Value::Object(Default::default());
        for layer in layers {
            merge_layer(&mut merged, &layer.payload);
        }
        self.aegis_config = Some(merged);
    }

    /// The runtime catalogue was read from `merged`. One that is stored and
    /// cannot be read gives way to the file's, so it is not in force.
    pub(crate) fn took_runtime_registry(&mut self, merged: &MergedConfig) {
        let none_stored = merged.payload.as_object().is_some_and(|m| m.is_empty());
        if none_stored || StandardRuntimeRegistry::from_merged_config(merged).is_ok() {
            self.runtime_registry = Some(merged.payload.clone());
        }
    }

    /// Confirm the node's newest version if it is what this start took up,
    /// and answer it.
    pub(crate) async fn confirm(
        &self,
        versions: &dyn NodeConfigVersions,
        node_id: &NodeId,
    ) -> anyhow::Result<Option<ConfigVersion>> {
        let (Some(aegis_config), Some(runtime_registry)) =
            (&self.aegis_config, &self.runtime_registry)
        else {
            return Ok(None);
        };
        let Some(standing) = versions.standing(node_id).await? else {
            return Ok(None);
        };
        let newest = standing.assigned;
        if newest.aegis_config != *aegis_config || newest.runtime_registry != *runtime_registry {
            return Ok(None);
        }
        let recorded = versions.acknowledge(node_id, newest.version).await?;
        Ok(recorded.then_some(newest.version))
    }

    /// [`confirm`](Self::confirm), tried again while the database does not
    /// answer.
    pub(crate) async fn confirm_started(
        self,
        versions: Arc<dyn NodeConfigVersions>,
        node_id: NodeId,
    ) {
        for attempt in 1..=TRIES {
            match self.confirm(versions.as_ref(), &node_id).await {
                Ok(Some(version)) => {
                    tracing::info!(%node_id, %version, "This node runs the newest version of its configuration");
                    return;
                }
                Ok(None) => {
                    tracing::warn!(
                        %node_id,
                        "This node does not run the newest version of its stored configuration; it confirms none"
                    );
                    return;
                }
                Err(error) => {
                    tracing::error!(%node_id, %error, attempt, "The configuration version this node runs could not be recorded");
                }
            }
            if attempt < TRIES {
                tokio::time::sleep(BETWEEN_TRIES).await;
            }
        }
    }
}

#[cfg(test)]
#[path = "started_config_tests.rs"]
mod started_config_tests;
