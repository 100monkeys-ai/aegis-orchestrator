// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The configuration file each node started with, for an operator to read
//! (AEGIS ADR-073 section 5b). It is on the node alone, and the registry does
//! not hold it (ADR-061), so a node that is asked for another's file asks that
//! node.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;

use crate::domain::cluster::NodeId;
use crate::domain::local_config::LocalConfig;

/// How long a member may take to answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// The call to another member of the cluster.
#[async_trait::async_trait]
pub trait PeerLocalConfigs: Send + Sync {
    /// The file `node`, reached at `address`, started with, as `node` itself
    /// cleaned it; `None` when it started without one.
    async fn local_config(
        &self,
        address: &str,
        node: NodeId,
    ) -> anyhow::Result<Option<LocalConfig>>;
}

/// This node's own file, and the way to the others'.
pub struct LocalConfigs {
    me: Option<NodeId>,
    own: Option<LocalConfig>,
    peers: OnceLock<Arc<dyn PeerLocalConfigs>>,
}

impl LocalConfigs {
    /// `me` is `None` on a node whose configured id is no UUID: no node is
    /// asked for under such a name.
    pub fn new(me: Option<NodeId>, own: Option<LocalConfig>) -> Self {
        Self {
            me,
            own,
            peers: OnceLock::new(),
        }
    }

    /// Ask the other members over `peers` from here on. Without it no other
    /// node can be asked.
    pub fn ask_peers_over(&self, peers: Arc<dyn PeerLocalConfigs>) {
        if self.peers.set(peers).is_err() {
            tracing::error!("the way to the other members' files was set twice; the first stays");
        }
    }

    pub fn is_me(&self, node: NodeId) -> bool {
        self.me == Some(node)
    }

    /// The file this node started with; `None` when it started without one.
    pub fn own(&self) -> Option<&LocalConfig> {
        self.own.as_ref()
    }

    /// Ask `node`, another member, at `address`.
    pub async fn ask(&self, address: &str, node: NodeId) -> anyhow::Result<Option<LocalConfig>> {
        let peers = self
            .peers
            .get()
            .context("this node has no way to ask another for its file")?;
        tokio::time::timeout(ANSWER_WITHIN, peers.local_config(address, node))
            .await
            .context("the node did not answer in time")?
    }
}
