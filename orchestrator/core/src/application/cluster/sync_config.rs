// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SyncConfig Use Case (ADR-060, ADR-061)
//!
//! A node says which version of its configuration it runs, and is sent the
//! newest one when that is another.

use crate::domain::cluster::{ConfigType, NodeId};
use crate::domain::node_config_versions::{ConfigVersion, NodeConfigVersions};
use std::sync::Arc;

pub struct SyncConfigUseCase {
    versions: Arc<dyn NodeConfigVersions>,
}

impl SyncConfigUseCase {
    pub fn new(versions: Arc<dyn NodeConfigVersions>) -> Self {
        Self { versions }
    }

    /// `running` is the version the node says it runs, which confirms it; a
    /// node that runs none sends any other text.
    pub async fn execute(
        &self,
        node_id: &NodeId,
        running: &str,
    ) -> anyhow::Result<SyncConfigResult> {
        let running = ConfigVersion::parse(running);
        if let Some(version) = running {
            self.versions.acknowledge(node_id, version).await?;
        }
        let Some(standing) = self.versions.standing(node_id).await? else {
            return Ok(SyncConfigResult::NotRegistered);
        };
        let newest = standing.assigned;
        if running == Some(newest.version) {
            return Ok(SyncConfigResult::UpToDate);
        }
        let config_delta = serde_json::json!({
            (ConfigType::AegisConfig.to_string()): newest.aegis_config,
            (ConfigType::RuntimeRegistry.to_string()): newest.runtime_registry,
        })
        .to_string();
        self.versions
            .record_distributed(node_id, newest.version)
            .await?;
        Ok(SyncConfigResult::Updated {
            latest_version: newest.version.to_string(),
            config_delta,
        })
    }
}

pub enum SyncConfigResult {
    UpToDate,
    Updated {
        latest_version: String,
        /// The whole snapshot as JSON, each kind under its name.
        config_delta: String,
    },
    /// The registry does not hold the node.
    NotRegistered,
}
