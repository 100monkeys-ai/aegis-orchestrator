// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A decommissioned or rejected node stays out of the cluster (AEGIS ADR-061,
//! Updates of 2026-12-23 and 2027-01-01; zaru ITEM-1839).
//!
//! An operator decommissions or rejects a node, and only an operator undoes
//! it. Until then it may not join, attest, answer a challenge or register:
//! whatever it presents, a new enrolment token or an unexpired node token
//! included.

use anyhow::{anyhow, Result};

use crate::domain::cluster::{NodeId, NodeRegistryRepository, RegistryStatus};

const DECOMMISSIONED: &str = "This node is decommissioned";
const REJECTED: &str = "This node was rejected by an operator";

/// Why a node of this status may not come in; `None` when it may.
pub fn registry_refusal(status: RegistryStatus) -> Option<String> {
    let why = match status {
        RegistryStatus::Pending | RegistryStatus::Active => return None,
        RegistryStatus::Rejected => REJECTED,
        RegistryStatus::Decommissioned => DECOMMISSIONED,
    };
    Some(format!(
        "{why}. An operator must recommission it before it can join the cluster."
    ))
}

/// Whether `message` is such a refusal; the gRPC layer maps it to
/// `PermissionDenied`.
pub fn is_registry_refusal(message: &str) -> bool {
    message.starts_with(DECOMMISSIONED) || message.starts_with(REJECTED)
}

/// Refuse `node_id` when the registry holds it as decommissioned or rejected.
/// A registry that cannot be read refuses it too.
pub(super) async fn refuse_if_out(
    registry: &dyn NodeRegistryRepository,
    node_id: &NodeId,
) -> Result<()> {
    let registered = registry.find_registered_node(node_id).await?;
    match registered.and_then(|node| registry_refusal(node.registry_status)) {
        Some(refusal) => Err(anyhow!(refusal)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::RegistryHolding;
    use super::*;

    #[tokio::test]
    async fn a_node_an_operator_took_out_is_refused_in_words_that_say_so() {
        let node = NodeId::new();
        for (status, says) in [
            (RegistryStatus::Rejected, "rejected"),
            (RegistryStatus::Decommissioned, "decommissioned"),
        ] {
            let refused = refuse_if_out(&RegistryHolding(Some(status)), &node)
                .await
                .expect_err("it came in")
                .to_string();
            assert!(refused.contains(says), "{refused}");
            assert!(is_registry_refusal(&refused), "{refused}");
        }
        for status in [
            None,
            Some(RegistryStatus::Pending),
            Some(RegistryStatus::Active),
        ] {
            let may = refuse_if_out(&RegistryHolding(status), &node).await;
            assert!(may.is_ok(), "{status:?}");
        }
    }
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
