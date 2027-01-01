// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The versions of a node's configuration, and how far the node is with them
//! (ADR-061, DEC-61 clauses 2 and 3).
//!
//! The registry numbers the configuration stored for each node: the layers
//! that apply to it, merged, of both kinds (`aegis-config` and
//! `runtime-registry`) under one number, which grows whenever that content
//! changes, whichever layer changed. What the node's own file holds is not
//! part of it: the registry does not own that.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cluster::NodeId;

/// The number of one version of a node's configuration, 1 or more. A later
/// version of the same node has a greater one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigVersion(i64);

impl ConfigVersion {
    pub const FIRST: Self = Self(1);

    pub fn new(number: i64) -> Option<Self> {
        (number > 0).then_some(Self(number))
    }

    /// `None` for a text that is no version's number.
    pub fn parse(text: &str) -> Option<Self> {
        text.parse().ok().and_then(Self::new)
    }

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }

    pub fn number(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for ConfigVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// How far a node is with the newest version of its configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssignmentState {
    /// The node has never confirmed a version, and was not sent this one.
    Assigned,
    /// It was sent to the node, which has not confirmed it.
    Distributed,
    /// The node confirmed that it runs it.
    Acknowledged,
    /// The node runs another one, and was not sent this one.
    Stale,
}

/// One version of a node's configuration.
#[derive(Debug, Clone)]
pub struct NodeConfigSnapshot {
    pub version: ConfigVersion,
    pub aegis_config: Value,
    pub runtime_registry: Value,
    pub assigned_at: DateTime<Utc>,
}

/// A node's newest version, and what is known of the node and it.
#[derive(Debug, Clone)]
pub struct NodeConfigStanding {
    pub assigned: NodeConfigSnapshot,
    /// The newest version was sent to the node.
    pub distributed: bool,
    /// The version the node last confirmed that it runs.
    pub acknowledged: Option<ConfigVersion>,
}

impl NodeConfigStanding {
    pub fn state(&self) -> AssignmentState {
        match self.acknowledged {
            Some(running) if running == self.assigned.version => AssignmentState::Acknowledged,
            _ if self.distributed => AssignmentState::Distributed,
            Some(_) => AssignmentState::Stale,
            None => AssignmentState::Assigned,
        }
    }

    /// The version that waits for the node, when it does not run the newest.
    pub fn pending(&self) -> Option<ConfigVersion> {
        (self.state() != AssignmentState::Acknowledged).then_some(self.assigned.version)
    }
}

/// The versions of every registered node's configuration.
#[async_trait::async_trait]
pub trait NodeConfigVersions: Send + Sync {
    /// The node's newest version, numbered now if what is stored for it has
    /// changed since the last one; `None` when the registry does not hold
    /// the node.
    async fn standing(&self, node_id: &NodeId) -> anyhow::Result<Option<NodeConfigStanding>>;
    /// `version` was sent to the node.
    async fn record_distributed(
        &self,
        node_id: &NodeId,
        version: ConfigVersion,
    ) -> anyhow::Result<()>;
    /// The node says that it runs `version`. Only the node's own word is
    /// recorded here: that one was sent proves nothing. `false`, and nothing
    /// recorded, when `version` is none that is kept for the node.
    async fn acknowledge(&self, node_id: &NodeId, version: ConfigVersion) -> anyhow::Result<bool>;
}

/// Merge a configuration layer over those before it: an object field by
/// field, anything else whole.
pub fn merge_layer(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                merge_layer(base.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}
