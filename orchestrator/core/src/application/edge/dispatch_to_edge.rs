// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §D — single-target reverse-RPC dispatch.

use prost_types::Struct;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::domain::edge::{EdgeDaemonRepository, EdgeRouterError, EdgeSupport};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::aegis_cluster_proto::{
    edge_command::Command as OutCmd, CancelCommand, EdgeCommand, EdgeResult, InvokeToolCommand,
    SealEnvelope,
};
use crate::infrastructure::edge::command_seal::{sealed_command_id, EdgeCommandSigner};
use crate::infrastructure::edge::EdgeConnectionRegistry;

/// Runs a dispatch on a stream another process holds (ADR-152 D8): the
/// member whose Relay Coordinator holds it, reached over the members'
/// mutual TLS, or this member's own Relay Coordinator.
#[async_trait::async_trait]
pub trait RemoteEdgeInvoker: Send + Sync {
    /// `from_peer`: the dispatch already crossed members; it may go to this
    /// member's own Relay Coordinator but never to another member.
    async fn invoke(
        &self,
        req: &DispatchRequest,
        from_peer: bool,
    ) -> Result<EdgeResult, EdgeRouterError>;
}

pub struct DispatchToEdgeService {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    registry: EdgeConnectionRegistry,
    remote: std::sync::OnceLock<Arc<dyn RemoteEdgeInvoker>>,
    /// zaru ITEM-1480: seals every command that starts in this process.
    signer: std::sync::OnceLock<Arc<EdgeCommandSigner>>,
}

#[derive(Debug, Clone)]
pub struct DispatchRequest {
    pub node_id: NodeId,
    pub tenant_id: TenantId,
    pub tool_name: String,
    pub args: Struct,
    pub security_context_name: String,
    pub user_seal_envelope: SealEnvelope,
    pub deadline: Duration,
}

impl DispatchToEdgeService {
    pub fn new(edge_repo: Arc<dyn EdgeDaemonRepository>, registry: EdgeConnectionRegistry) -> Self {
        Self {
            edge_repo,
            registry,
            remote: std::sync::OnceLock::new(),
            signer: std::sync::OnceLock::new(),
        }
    }

    /// ADR-152 D8: an edge whose stream this process does not hold is
    /// reached through `remote` (set once the cluster's transport exists).
    pub fn set_remote(&self, remote: Arc<dyn RemoteEdgeInvoker>) {
        let _ = self.remote.set(remote);
    }

    /// zaru ITEM-1480 (Q-53; ADR-167 D1): seal every command with the SEAL
    /// issuer key. An edge refuses a command it cannot verify against the
    /// keys it pinned at enrolment.
    pub fn set_command_signer(&self, signer: Arc<EdgeCommandSigner>) {
        let _ = self.signer.set(signer);
    }

    /// The signer whose keys an enrolling edge pins (`ChallengeNode`).
    pub fn command_signer(&self) -> Option<&Arc<EdgeCommandSigner>> {
        self.signer.get()
    }

    pub async fn dispatch(&self, req: DispatchRequest) -> Result<EdgeResult, EdgeRouterError> {
        self.dispatch_from(req, false).await
    }

    /// A dispatch a peer forwarded here (InvokeEdgeTool): this process's
    /// streams, or this member's own Relay Coordinator, never another member.
    pub async fn dispatch_forwarded(
        &self,
        req: DispatchRequest,
    ) -> Result<EdgeResult, EdgeRouterError> {
        self.dispatch_from(req, true).await
    }

    async fn dispatch_from(
        &self,
        req: DispatchRequest,
        from_peer: bool,
    ) -> Result<EdgeResult, EdgeRouterError> {
        // Tenant-ownership check.
        let edge = match self.edge_repo.get(&req.node_id).await {
            Ok(Some(e)) => e,
            _ => {
                return Err(EdgeRouterError::EdgeUnavailable {
                    node_id: req.node_id,
                })
            }
        };
        if edge.tenant_id != req.tenant_id {
            return Err(EdgeRouterError::CrossTenantAccessDenied {
                node_id: req.node_id,
                tenant: req.tenant_id.as_str().to_string(),
            });
        }
        // zaru ITEM-818: an older daemon ignores what it does not know, and
        // would answer for a command it did not run as asked.
        let gives = |key: &str| req.args.fields.contains_key(key);
        if let Some(needs) = EdgeSupport::needed_by(&req.tool_name, gives) {
            let declared = &edge.capabilities.local_tools;
            if !declared.iter().any(|tool| tool == needs.declared_as()) {
                return Err(EdgeRouterError::DaemonTooOld {
                    node_id: req.node_id,
                    needs,
                });
            }
        }

        // zaru ITEM-1480, ITEM-1864 (Q-79): the core a call starts in seals the
        // command, and nothing that forwards it does. A forwarded command
        // keeps the id and the seal it came with, so a relay needs no key,
        // and one that came without a seal is refused by the edge.
        let mut req = req;
        let command_id = from_peer
            .then(|| sealed_command_id(&req.user_seal_envelope))
            .flatten()
            .unwrap_or_else(Uuid::new_v4);
        let mut invoke = InvokeToolCommand {
            command_id: command_id.to_string(),
            security_context_name: req.security_context_name.clone(),
            seal_envelope: Some(req.user_seal_envelope.clone()),
            tool_name: req.tool_name.clone(),
            args: Some(req.args.clone()),
            deadline: Some(prost_types::Duration {
                seconds: req.deadline.as_secs() as i64,
                nanos: 0,
            }),
        };
        match self.signer.get() {
            _ if from_peer => {}
            Some(signer) => {
                if let Err(e) = signer.seal(&mut invoke, &req.node_id.to_string()) {
                    tracing::error!(
                        node_id = %req.node_id,
                        error = %e,
                        "could not seal the edge command; it was not sent"
                    );
                    return Err(EdgeRouterError::EdgeUnavailable {
                        node_id: req.node_id,
                    });
                }
            }
            None => tracing::warn!(
                node_id = %req.node_id,
                "no edge command signer is configured; the edge refuses this unsealed command"
            ),
        }

        let Some(sender) = self.registry.get(&req.node_id) else {
            req.user_seal_envelope = invoke.seal_envelope.unwrap_or_default();
            return match self.remote.get() {
                Some(remote) => remote.invoke(&req, from_peer).await,
                None => Err(EdgeRouterError::EdgeUnavailable {
                    node_id: req.node_id,
                }),
            };
        };

        let pending = self.registry.pending().clone();
        let rx = pending.register(command_id, req.node_id);

        let cmd = EdgeCommand {
            command: Some(OutCmd::InvokeTool(invoke)),
        };
        if sender.send(cmd).await.is_err() {
            pending.fail(&command_id, EdgeRouterError::EdgeDisconnected);
            return Err(EdgeRouterError::EdgeDisconnected);
        }

        match tokio::time::timeout(req.deadline, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(EdgeRouterError::EdgeDisconnected),
            Err(_) => {
                // Timeout — best-effort cancel.
                let cancel = EdgeCommand {
                    command: Some(OutCmd::Cancel(CancelCommand {
                        command_id: command_id.to_string(),
                    })),
                };
                let _ = sender.send(cancel).await;
                pending.fail(&command_id, EdgeRouterError::Timeout(req.deadline));
                Err(EdgeRouterError::Timeout(req.deadline))
            }
        }
    }
}

#[cfg(test)]
#[path = "dispatch_seal_tests.rs"]
mod seal_tests;
