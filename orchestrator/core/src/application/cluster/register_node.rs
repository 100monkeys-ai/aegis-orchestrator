// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

use crate::application::cluster::decommission::refuse_if_out;
use crate::application::cluster::refusal::refused;
use crate::domain::cluster::{
    ClusterId, ConfigScope, ConfigType, NodeCapabilityAdvertisement, NodeClusterRepository,
    NodeConfigAssignment, NodeId, NodePeer, NodePeerStatus, NodeRegistryRepository, RegisteredNode,
    RuntimeRegistryAssignment,
};
use crate::domain::cluster_membership::DutyFence;
use anyhow::Result;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;

pub struct RegisterNodeRequest {
    pub node_id: NodeId,
    pub capabilities: NodeCapabilityAdvertisement,
    pub grpc_address: String,
}

pub struct RegisterNodeResponse {
    pub accepted: bool,
    pub cluster_id: ClusterId,
    pub message: String,
}

pub struct RegisterNodeUseCase {
    cluster_repo: Arc<dyn NodeClusterRepository>,
    registry_repo: Arc<dyn NodeRegistryRepository>,
    _controller_node_id: NodeId,
}

impl RegisterNodeUseCase {
    pub fn new(
        cluster_repo: Arc<dyn NodeClusterRepository>,
        registry_repo: Arc<dyn NodeRegistryRepository>,
        controller_node_id: NodeId,
    ) -> Self {
        Self {
            cluster_repo,
            registry_repo,
            _controller_node_id: controller_node_id,
        }
    }

    pub async fn execute(&self, req: RegisterNodeRequest) -> Result<RegisterNodeResponse> {
        // A node token issued before the node was decommissioned is still
        // valid, and does not bring the node back. A registry that cannot be
        // read refuses the node too, and either way it is given no work.
        if let Err(e) = refuse_if_out(self.registry_repo.as_ref(), &req.node_id).await {
            self.stop_routing_to(&req.node_id).await;
            return Err(e);
        }

        // 1. Find existing peer (must be attested)
        let existing = self.cluster_repo.find_peer(&req.node_id).await?;

        let role = match &existing {
            Some(p) => p.role,
            None => {
                // In some cases we might allow auto-registration if security is handled by gRPC interceptor
                // but ADR says attestation must come first.
                return Err(refused("Node not attested. Handshake required."));
            }
        };

        // 2. The peer as this registration makes it
        let peer = NodePeer {
            node_id: req.node_id,
            role,
            public_key: existing.unwrap().public_key, // Preserve public key from attestation
            capabilities: req.capabilities,
            grpc_address: req.grpc_address,
            status: NodePeerStatus::Active,
            last_heartbeat_at: Utc::now(),
            registered_at: Utc::now(),
        };

        // 3. Create registered node record (ADR-061), before the peer: a node
        //    the registry cannot record is refused, and is given no work. One
        //    it did not know waits for an operator's approval, and the store
        //    keeps its peer out of routing until then.
        let registered_node = RegisteredNode::from_peer(
            &peer,
            String::new(), // hostname populated by node on first heartbeat
            String::new(), // software_version populated by node
            HashMap::new(),
            None,
        );
        if let Err(e) = self
            .registry_repo
            .upsert_registered_node(&registered_node)
            .await
        {
            self.stop_routing_to(&req.node_id).await;
            return Err(e.context("the node registry could not record the node"));
        }
        self.cluster_repo.upsert_peer(&peer).await?;

        // 4. Create the initial assignments (ADR-061). A node joins the
        //    cluster independently of its config assignment, so a failure here
        //    is reported and the next registration writes them again.
        if let Err(e) = self.assign_initial_config(&req.node_id).await {
            tracing::error!(
                node_id = %req.node_id,
                error = %e,
                "the node registered without its initial config assignments"
            );
        }

        // 5. Return the fixed single-node cluster identifier used by the current baseline.
        let cluster_id = ClusterId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_DNS,
            b"aegis-cluster",
        ));

        Ok(RegisterNodeResponse {
            accepted: true,
            cluster_id,
            message: "Node registered successfully".to_string(),
        })
    }

    /// The node's config layer, and the default runtime registry for a node
    /// that has none: one it was given is kept when it registers again.
    async fn assign_initial_config(&self, node_id: &NodeId) -> Result<()> {
        self.registry_repo
            .assign_config(&NodeConfigAssignment {
                node_id: *node_id,
                config_type: ConfigType::AegisConfig,
                scope: ConfigScope::Node,
                assigned_at: Utc::now(),
            })
            .await?;

        let assigned = self
            .registry_repo
            .get_runtime_registry_assignments(node_id)
            .await?;
        if assigned.is_empty() {
            self.registry_repo
                .assign_runtime_registry(&RuntimeRegistryAssignment {
                    node_id: *node_id,
                    registry_name: "default".to_string(),
                    assigned_at: Utc::now(),
                })
                .await?;
        }
        Ok(())
    }

    /// `ChallengeNode` left the peer `Active`, and the router picks active
    /// peers. The row is kept, because its pinned key is what lets the node
    /// attest again without a new enrolment token. This answers a call and is
    /// no cluster duty, so there is no duty epoch to fence it with.
    async fn stop_routing_to(&self, node_id: &NodeId) {
        if let Err(e) = self
            .cluster_repo
            .mark_unhealthy(node_id, DutyFence::Solo)
            .await
        {
            tracing::error!(
                node_id = %node_id,
                error = %e,
                "a node that failed to register is still active until the health sweep"
            );
        }
    }
}
