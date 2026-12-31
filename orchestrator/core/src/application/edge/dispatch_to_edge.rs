// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §D — single-target reverse-RPC dispatch.

use prost_types::value::Kind;
use prost_types::Struct;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::domain::edge::{EdgeDaemonRepository, EdgeRouterError, EdgeSupport, Enrolment};
use crate::domain::edge_secrets::{record_before_sending, EdgeSecretLog, NotRecorded};
use crate::domain::edge_spoke::SSH_HOST_RUN;
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::domain::workspace_secrets::{fit_one_command, SecretRef, EDGE_STEP_SECRETS_ARG};
use crate::infrastructure::aegis_cluster_proto::{
    edge_command::Command as OutCmd, EdgeCommand, EdgeResult, InvokeToolCommand, SealEnvelope,
};
use crate::infrastructure::edge::command_seal::{sealed_command_id, EdgeCommandSigner};
use crate::infrastructure::edge::{EdgeCommandTx, EdgeConnectionRegistry, PendingEdgeCalls};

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
    /// zaru ITEM-907: which secrets each edge is sent.
    secret_log: std::sync::OnceLock<Arc<dyn EdgeSecretLog>>,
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
    /// Whether the edge is told to stop when this dispatch is dropped before
    /// it is answered. It crosses members with the call, so the process that
    /// holds the stream is the one that acts on it.
    pub stop_if_abandoned: bool,
}

/// A command sent to an edge and not answered yet. Dropped so, it stops
/// waiting for the answer, and cancels the command on the edge when the
/// request asked for that (zaru ITEM-819).
struct Unanswered {
    command_id: Uuid,
    node_id: NodeId,
    to_edge: EdgeCommandTx,
    pending: PendingEdgeCalls,
    signer: Option<Arc<EdgeCommandSigner>>,
    stop_if_abandoned: bool,
    answered: bool,
}

impl Unanswered {
    /// Seals the cancel of this command and sends it, on a task of its own:
    /// neither a drop nor a caller past its deadline waits for the seal or
    /// for room on the stream. A cancel that cannot be sealed is not sent:
    /// the edge acts on no other (ADR-167 D1).
    fn send_cancel(&self) {
        let (Some(signer), Ok(runtime)) =
            (self.signer.clone(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let to_edge = self.to_edge.clone();
        let (command_id, node_id) = (self.command_id, self.node_id);
        runtime.spawn(async move {
            let sealed = signer
                .cancel(&command_id.to_string(), &node_id.to_string())
                .await;
            match sealed {
                Ok(cancel) => {
                    let cancel = EdgeCommand {
                        command: Some(OutCmd::Cancel(cancel)),
                    };
                    let _ = to_edge.send(cancel).await;
                }
                Err(e) => tracing::error!(
                    %node_id,
                    %command_id,
                    error = %e,
                    "could not seal the cancel of an edge command; it was not sent"
                ),
            }
        });
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        self.pending
            .fail(&self.command_id, EdgeRouterError::EdgeDisconnected);
        if self.stop_if_abandoned {
            self.send_cancel();
        }
    }
}

impl DispatchRequest {
    /// The tool that runs on the host, and its arguments: those that
    /// `ssh.host.run` carries for a spoke, or the call's own.
    fn on_the_host(&self) -> (&str, Option<&Struct>) {
        if self.tool_name != SSH_HOST_RUN {
            return (&self.tool_name, Some(&self.args));
        }
        let carried = |key: &str| self.args.fields.get(key).and_then(|v| v.kind.as_ref());
        let tool = match carried("tool") {
            Some(Kind::StringValue(tool)) => tool.as_str(),
            _ => "",
        };
        let args = match carried("args") {
            Some(Kind::StructValue(args)) => Some(args),
            _ => None,
        };
        (tool, args)
    }

    /// The secrets that a `cmd.run` is given, on its host's own edge or
    /// through a hub.
    fn secrets(&self) -> Option<&Struct> {
        let (tool, args) = self.on_the_host();
        let sent = args?.fields.get(EDGE_STEP_SECRETS_ARG);
        match &sent.filter(|_| tool == "cmd.run")?.kind {
            Some(Kind::StructValue(sent)) => Some(sent),
            _ => None,
        }
    }

    /// The edge of the host that an `ssh.host.run` runs on, where its spoke
    /// names one.
    fn host_through_hub(&self) -> Option<NodeId> {
        let Some(Kind::StructValue(spoke)) = self.args.fields.get("spoke")?.kind.as_ref() else {
            return None;
        };
        match spoke.fields.get("daemon")?.kind.as_ref()? {
            Kind::StringValue(id) => Uuid::parse_str(id).ok().map(NodeId),
            _ => None,
        }
    }

    /// Those of its workspace, by name.
    fn secret_names(&self) -> BTreeSet<String> {
        let names = self.secrets().into_iter().flat_map(|s| s.fields.keys());
        // The edge refuses a name that is no reference.
        let references = names.filter_map(|name| SecretRef::parse(name));
        references.map(|reference| reference.to_string()).collect()
    }

    /// Their values.
    fn secret_values(&self) -> impl Iterator<Item = &str> {
        let values = self.secrets().into_iter().flat_map(|s| s.fields.values());
        values.filter_map(|value| match &value.kind {
            Some(Kind::StringValue(value)) => Some(value.as_str()),
            _ => None,
        })
    }

    /// The run or the session the orchestrator attests the call is made in.
    fn attested_run(&self) -> Option<&str> {
        let payload = self.user_seal_envelope.payload.as_ref()?;
        let Some(Kind::StructValue(attestation)) = &payload.fields.get("attestation")?.kind else {
            return None;
        };
        match &attestation.fields.get("reference")?.kind {
            Some(Kind::StringValue(reference)) => Some(reference),
            _ => None,
        }
    }
}

impl DispatchToEdgeService {
    pub fn new(edge_repo: Arc<dyn EdgeDaemonRepository>, registry: EdgeConnectionRegistry) -> Self {
        Self {
            edge_repo,
            registry,
            remote: std::sync::OnceLock::new(),
            signer: std::sync::OnceLock::new(),
            secret_log: std::sync::OnceLock::new(),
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

    /// zaru ITEM-907: record in `log` which secrets each edge is sent. A
    /// command with a secret is not sent before this is set.
    pub fn set_secret_log(&self, log: Arc<dyn EdgeSecretLog>) {
        let _ = self.secret_log.set(log);
    }

    /// The signer whose keys an enrolling edge pins (`ChallengeNode`).
    pub fn command_signer(&self) -> Option<&Arc<EdgeCommandSigner>> {
        self.signer.get()
    }

    pub async fn dispatch(&self, req: DispatchRequest) -> Result<EdgeResult, EdgeRouterError> {
        self.dispatch_from(req, false, None).await
    }

    /// [`Self::dispatch`], for what is meant for one enrolment of the edge
    /// alone. An edge that is enrolled otherwise by now is not available.
    pub async fn dispatch_to(
        &self,
        edge: &Enrolment,
        req: DispatchRequest,
    ) -> Result<EdgeResult, EdgeRouterError> {
        self.dispatch_from(req, false, Some(edge)).await
    }

    /// A dispatch a peer forwarded here (InvokeEdgeTool): this process's
    /// streams, or this member's own Relay Coordinator, never another member.
    pub async fn dispatch_forwarded(
        &self,
        req: DispatchRequest,
    ) -> Result<EdgeResult, EdgeRouterError> {
        self.dispatch_from(req, true, None).await
    }

    /// The enrolment of the host that `req`, an `ssh.host.run`, runs on: an
    /// edge of the same tenant. Without one there is nothing to record its
    /// secrets for, and they are not sent.
    async fn host_through_hub(&self, req: &DispatchRequest) -> Result<Enrolment, NotRecorded> {
        let Some(host) = req.host_through_hub() else {
            return Err(NotRecorded(req.node_id));
        };
        match self.edge_repo.get(&host).await {
            Ok(Some(edge)) if edge.tenant_id == req.tenant_id => Ok(edge.enrolment()),
            _ => Err(NotRecorded(host)),
        }
    }

    async fn dispatch_from(
        &self,
        req: DispatchRequest,
        from_peer: bool,
        only: Option<&Enrolment>,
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
        if only.is_some_and(|only| *only != edge.enrolment()) {
            return Err(EdgeRouterError::EdgeUnavailable {
                node_id: req.node_id,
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

        fit_one_command(req.secret_values())?;

        // The member the call started in has recorded a forwarded one.
        if !from_peer {
            let secrets = req.secret_names();
            let log = self.secret_log.get();
            record_before_sending(log, &edge.enrolment(), req.attested_run(), &secrets).await?;
            // ADR-157 clause 29: what goes through a hub reaches the host
            // too, so it is on the host's record as well as on the hub's.
            if req.tool_name == SSH_HOST_RUN && !secrets.is_empty() {
                let host = self.host_through_hub(&req).await?;
                record_before_sending(log, &host, req.attested_run(), &secrets).await?;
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
                if let Err(e) = signer.seal(&mut invoke, &req.node_id.to_string()).await {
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
        let mut call = Unanswered {
            command_id,
            node_id: req.node_id,
            to_edge: sender.clone(),
            pending: pending.clone(),
            signer: self.signer.get().cloned(),
            stop_if_abandoned: req.stop_if_abandoned,
            answered: false,
        };

        let cmd = EdgeCommand {
            command: Some(OutCmd::InvokeTool(invoke)),
        };
        if sender.send(cmd).await.is_err() {
            call.answered = true;
            pending.fail(&command_id, EdgeRouterError::EdgeDisconnected);
            return Err(EdgeRouterError::EdgeDisconnected);
        }

        let answer = tokio::time::timeout(req.deadline, rx).await;
        call.answered = true;
        match answer {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(EdgeRouterError::EdgeDisconnected),
            Err(_) => {
                // Timeout — best-effort cancel.
                call.send_cancel();
                pending.fail(&command_id, EdgeRouterError::Timeout(req.deadline));
                Err(EdgeRouterError::Timeout(req.deadline))
            }
        }
    }
}

#[cfg(test)]
#[path = "dispatch_seal_tests.rs"]
mod seal_tests;
