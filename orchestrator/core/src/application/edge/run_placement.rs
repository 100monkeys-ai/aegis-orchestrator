// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Which edge host may run a run's containers (ADR-117, Update of
//! 2026-12-23; DEC-117 clause 10; zaru ITEM-907).
//!
//! A run placed on an edge host runs there or is refused: it is never run
//! hosted instead, and choosing hosted is its caller's to do.

use std::sync::Arc;

use crate::domain::edge::{EdgeDaemonRepository, EDGE_RUNNER_TOOL};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::edge::EdgeConnectionRegistry;

/// The edge hosts that run containers for their own tenant's runs.
pub struct EdgeRunners {
    edges: Arc<dyn EdgeDaemonRepository>,
    streams: EdgeConnectionRegistry,
}

impl EdgeRunners {
    pub fn new(edges: Arc<dyn EdgeDaemonRepository>, streams: EdgeConnectionRegistry) -> Self {
        Self { edges, streams }
    }

    /// Why a run of `tenant` may not be placed on edge host `node`, in a
    /// sentence, or `None` when it may.
    pub async fn refusal(&self, tenant: &TenantId, node: NodeId) -> Option<String> {
        let why = self.why_not(tenant, node).await?;
        Some(format!(
            "{why}; nothing was started, and it is not run hosted instead"
        ))
    }

    async fn why_not(&self, tenant: &TenantId, node: NodeId) -> Option<String> {
        // An edge records its tenant and not who enrolled it, so on a team's
        // edge any member could run code on another member's machine.
        if tenant.consumer_user_sub().is_none() {
            return Some(
                "An edge host runs containers only in a personal tenant for now".to_string(),
            );
        }
        let edge = match self.edges.get(&node).await {
            Ok(edge) => edge.filter(|e| &e.tenant_id == tenant),
            Err(e) => {
                tracing::error!(
                    node_id = %node,
                    error = %e,
                    "could not read the edge host a run is placed on"
                );
                return Some(format!("Edge host {node} could not be read"));
            }
        };
        // Another tenant's host is answered as one that does not exist.
        let Some(edge) = edge else {
            return Some(format!("{node} is not an edge host of yours"));
        };
        if !edge
            .capabilities
            .local_tools
            .iter()
            .any(|tool| tool == EDGE_RUNNER_TOOL)
        {
            return Some(format!(
                "Edge host {node} does not run containers: its owner sets `cluster.edge.runner: true` in the host's own configuration, with Podman or Docker working and an `aegis` that knows the setting"
            ));
        }
        if !self.streams.is_connected(&node) {
            return Some(format!("Edge host {node} is not connected"));
        }
        None
    }
}
