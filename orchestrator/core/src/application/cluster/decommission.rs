// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A decommissioned node stays out of the cluster (AEGIS ADR-061, Update of
//! 2026-12-23; zaru ITEM-1839).
//!
//! An operator decommissions a node, and only an operator recommissions it.
//! Until then it may not attest, answer a challenge or register: whatever it
//! presents, a new enrolment token or an unexpired node token included.

use anyhow::{anyhow, Result};

use crate::domain::cluster::{NodeId, NodeRegistryRepository, RegistryStatus};

/// How the refusal of a decommissioned node begins; the gRPC layer maps it to
/// `PermissionDenied`.
pub const DECOMMISSIONED_REFUSAL: &str = "This node is decommissioned";

/// Refuse `node_id` when the registry holds it as decommissioned. A registry
/// that cannot be read refuses it too.
pub(super) async fn refuse_decommissioned(
    registry: &dyn NodeRegistryRepository,
    node_id: &NodeId,
) -> Result<()> {
    let registered = registry.find_registered_node(node_id).await?;
    if registered.is_some_and(|node| node.registry_status == RegistryStatus::Decommissioned) {
        return Err(anyhow!(
            "{DECOMMISSIONED_REFUSAL}. An operator must recommission it before it can join the cluster."
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use crate::domain::cluster::{
        NodeCapabilityAdvertisement, NodeConfigAssignment, NodeId, NodePeer, NodePeerStatus,
        NodeRegistryRepository, NodeRole, RegisteredNode, RegistryStatus,
        RuntimeRegistryAssignment,
    };

    /// A registry in which every node asked about has this status, or which
    /// knows none.
    pub(crate) struct RegistryHolding(pub(crate) Option<RegistryStatus>);

    #[async_trait::async_trait]
    impl NodeRegistryRepository for RegistryHolding {
        async fn find_registered_node(
            &self,
            node_id: &NodeId,
        ) -> anyhow::Result<Option<RegisteredNode>> {
            let now = chrono::Utc::now();
            let peer = NodePeer {
                node_id: *node_id,
                role: NodeRole::Worker,
                public_key: vec![],
                capabilities: NodeCapabilityAdvertisement::default(),
                grpc_address: String::new(),
                status: NodePeerStatus::Active,
                last_heartbeat_at: now,
                registered_at: now,
            };
            Ok(self.0.map(|registry_status| RegisteredNode {
                registry_status,
                ..RegisteredNode::from_peer(
                    &peer,
                    String::new(),
                    String::new(),
                    Default::default(),
                    None,
                )
            }))
        }
        async fn list_registered_nodes(&self) -> anyhow::Result<Vec<RegisteredNode>> {
            Ok(vec![])
        }
        async fn upsert_registered_node(&self, _: &RegisteredNode) -> anyhow::Result<()> {
            Ok(())
        }
        async fn set_decommissioned(
            &self,
            _: &NodeId,
            _: bool,
            _: &str,
        ) -> anyhow::Result<Option<RegisteredNode>> {
            Ok(None)
        }
        async fn assign_config(&self, _: &NodeConfigAssignment) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_config_assignments(
            &self,
            _: &NodeId,
        ) -> anyhow::Result<Vec<NodeConfigAssignment>> {
            Ok(vec![])
        }
        async fn assign_runtime_registry(
            &self,
            _: &RuntimeRegistryAssignment,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_runtime_registry_assignments(
            &self,
            _: &NodeId,
        ) -> anyhow::Result<Vec<RuntimeRegistryAssignment>> {
            Ok(vec![])
        }
    }
}
