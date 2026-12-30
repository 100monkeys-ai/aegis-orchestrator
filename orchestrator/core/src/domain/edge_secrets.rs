// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Which of its workspace's secrets each edge host was sent (zaru ITEM-907):
//! by name, `PATH#FIELD`, and never a value, so that a workspace knows what to
//! change when a machine is lost. It is recorded before a secret is sent, and
//! what cannot be recorded is not sent.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::domain::edge::Enrolment;
use crate::domain::shared_kernel::{NodeId, TenantId};

/// One secret an edge host was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentSecret {
    /// Its reference, `PATH#FIELD`.
    pub name: String,
    pub first_sent_at: DateTime<Utc>,
    pub last_sent_at: DateTime<Utc>,
    /// The run it was last sent for, where that is known.
    pub last_run: Option<String>,
}

/// Where that is recorded.
#[async_trait]
pub trait EdgeSecretLog: Send + Sync {
    /// Record that `edge` is about to be sent `secrets`, by name, for `run`:
    /// all of them, or an error. One that is no longer enrolled so is an
    /// error.
    async fn sending(
        &self,
        edge: &Enrolment,
        run: Option<&str>,
        secrets: &BTreeSet<String>,
    ) -> anyhow::Result<()>;

    /// What `edge` was sent while it was `tenant`'s, by name.
    async fn sent(&self, tenant: &TenantId, edge: &NodeId) -> anyhow::Result<Vec<SentSecret>>;
}

/// The secrets for an edge could not be recorded, so it was sent nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("nothing was sent to edge {0}: which secrets it would be given could not be recorded")]
pub struct NotRecorded(pub NodeId);

/// Record in `log` that `edge` is about to be sent `secrets` for `run`. They
/// are sent only on `Ok`. Without a log only a command with no secret is.
pub async fn record_before_sending(
    log: Option<&Arc<dyn EdgeSecretLog>>,
    edge: &Enrolment,
    run: Option<&str>,
    secrets: &BTreeSet<String>,
) -> Result<(), NotRecorded> {
    if secrets.is_empty() {
        return Ok(());
    }
    let node_id = edge.node_id;
    let Some(log) = log else {
        tracing::error!(%node_id, "this node has no record of the secrets edges are sent");
        return Err(NotRecorded(node_id));
    };
    log.sending(edge, run, secrets).await.map_err(|e| {
        tracing::error!(
            %node_id,
            error = %e,
            "could not record which secrets an edge is sent"
        );
        NotRecorded(node_id)
    })
}
