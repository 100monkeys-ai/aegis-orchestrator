// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Drives a [`crate::domain::edge_fleet::FleetCommand`] across resolved targets per its
//! [`FleetDispatchPolicy`]. Per-node results stream as [`FleetEvent`].

use prost_types::Struct;
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, Semaphore};

use super::registry::{FleetCommandHandle, FleetRegistry};
use crate::application::edge::dispatch_to_edge::{DispatchRequest, DispatchToEdgeService};
use crate::domain::cluster::{
    FailurePolicy, FleetCommandId, FleetDispatchPolicy, FleetMode, FleetSummary,
};
use crate::domain::edge::EdgeRouterError;
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::aegis_cluster_proto::SealEnvelope;

#[derive(Debug, Clone, Serialize)]
pub enum FleetEvent {
    Started {
        fleet_command_id: FleetCommandId,
        resolved: Vec<NodeId>,
        skipped: Vec<(NodeId, String)>,
    },
    NodeStarted {
        node_id: NodeId,
    },
    NodeProgress {
        node_id: NodeId,
        chunk: Vec<u8>,
        stderr: bool,
    },
    NodeCompleted {
        node_id: NodeId,
        ok: bool,
        exit_code: i32,
        error_kind: Option<String>,
        error_message: Option<String>,
        /// The tool's structured result, when it returns one (`host.apply`'s
        /// per-resource report, `host.facts`).
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
        /// What the call wrote to stdout and stderr, as UTF-8 (lossy).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stdout: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stderr: String,
    },
    Cancelled {
        reason: String,
    },
    Done {
        summary: FleetSummary,
    },
}

#[derive(Debug, Clone)]
pub struct FleetInvocation {
    pub fleet_command_id: FleetCommandId,
    pub tenant_id: TenantId,
    pub tool_name: String,
    pub args: Struct,
    pub security_context_name: String,
    pub user_seal_envelope: SealEnvelope,
    pub resolved: Vec<NodeId>,
    pub policy: FleetDispatchPolicy,
}

pub struct FleetDispatcher {
    dispatch: Arc<DispatchToEdgeService>,
    registry: FleetRegistry,
}

impl FleetDispatcher {
    pub fn new(dispatch: Arc<DispatchToEdgeService>, registry: FleetRegistry) -> Self {
        Self { dispatch, registry }
    }

    /// Spawn the fleet operation and return a stream of `FleetEvent`s.
    pub fn spawn(self: Arc<Self>, inv: FleetInvocation) -> mpsc::Receiver<FleetEvent> {
        let (cancel_tx, _) = broadcast::channel::<()>(8);
        self.registry.register(Self::handle(&inv, &cancel_tx));
        self.start(inv, cancel_tx)
    }

    /// Spawn the fleet operation under the id its caller named; `None`, and
    /// nothing started, when a command with that id is already in flight.
    pub async fn try_spawn(
        self: Arc<Self>,
        inv: FleetInvocation,
    ) -> Option<mpsc::Receiver<FleetEvent>> {
        let (cancel_tx, _) = broadcast::channel::<()>(8);
        self.registry
            .try_register(Self::handle(&inv, &cancel_tx))
            .await?;
        Some(self.start(inv, cancel_tx))
    }

    fn handle(inv: &FleetInvocation, cancel_tx: &broadcast::Sender<()>) -> FleetCommandHandle {
        FleetCommandHandle {
            fleet_command_id: inv.fleet_command_id,
            tenant_id: inv.tenant_id.clone(),
            cancel_tx: cancel_tx.clone(),
        }
    }

    /// Drive a registered fleet operation.
    fn start(
        self: Arc<Self>,
        inv: FleetInvocation,
        cancel_tx: broadcast::Sender<()>,
    ) -> mpsc::Receiver<FleetEvent> {
        let (tx, rx) = mpsc::channel::<FleetEvent>(64);
        let fleet_id = inv.fleet_command_id;
        let registry = self.registry.clone();
        let dispatcher = self.clone();
        tokio::spawn(async move {
            let _ = tx
                .send(FleetEvent::Started {
                    fleet_command_id: inv.fleet_command_id,
                    resolved: inv.resolved.clone(),
                    skipped: vec![],
                })
                .await;

            // require_min_targets guard.
            if let Some(min) = inv.policy.require_min_targets {
                if inv.resolved.len() < min {
                    let _ = tx
                        .send(FleetEvent::Cancelled {
                            reason: format!(
                                "require_min_targets={min} unmet ({} resolved)",
                                inv.resolved.len()
                            ),
                        })
                        .await;
                    let _ = tx
                        .send(FleetEvent::Done {
                            summary: FleetSummary {
                                ok: 0,
                                err: 0,
                                timed_out: 0,
                                skipped: inv.resolved.len(),
                            },
                        })
                        .await;
                    registry.remove(&fleet_id);
                    return;
                }
            }

            let summary = dispatcher
                .drive(inv.clone(), tx.clone(), cancel_tx.clone())
                .await;
            let _ = tx.send(FleetEvent::Done { summary }).await;
            registry.remove(&fleet_id);
        });
        rx
    }

    async fn drive(
        self: Arc<Self>,
        inv: FleetInvocation,
        tx: mpsc::Sender<FleetEvent>,
        cancel_tx: broadcast::Sender<()>,
    ) -> FleetSummary {
        let mut summary = FleetSummary {
            ok: 0,
            err: 0,
            timed_out: 0,
            skipped: 0,
        };

        match inv.policy.mode.clone() {
            FleetMode::Sequential => {
                for node_id in &inv.resolved {
                    if cancel_tx.receiver_count() > 0
                        && cancel_tx.clone().subscribe().try_recv().is_ok()
                    {
                        break;
                    }
                    let outcome = self
                        .clone()
                        .dispatch_one(&inv, *node_id, tx.clone(), cancel_tx.subscribe())
                        .await;
                    if !accumulate(&mut summary, &outcome, &inv.policy.failure_policy) {
                        let _ = cancel_tx.send(());
                        break;
                    }
                }
            }
            FleetMode::Parallel => {
                let max = inv.policy.max_concurrency.unwrap_or(inv.resolved.len());
                let sem = Arc::new(Semaphore::new(max.max(1)));
                let mut joins = Vec::new();
                for node_id in inv.resolved.iter().copied() {
                    let permit = sem.clone();
                    let inv_c = inv.clone();
                    let tx_c = tx.clone();
                    let cancel_rx = cancel_tx.subscribe();
                    let me = self.clone();
                    joins.push(tokio::spawn(async move {
                        let _p = permit.acquire_owned().await.ok()?;
                        Some(me.dispatch_one(&inv_c, node_id, tx_c, cancel_rx).await)
                    }));
                }
                for j in joins {
                    if let Ok(Some(outcome)) = j.await {
                        if !accumulate(&mut summary, &outcome, &inv.policy.failure_policy) {
                            let _ = cancel_tx.send(());
                        }
                    }
                }
            }
            FleetMode::Rolling { batch } => {
                let batch = batch.max(1);
                for chunk in inv.resolved.chunks(batch) {
                    let mut joins = Vec::new();
                    for node_id in chunk.iter().copied() {
                        let inv_c = inv.clone();
                        let tx_c = tx.clone();
                        let cancel_rx = cancel_tx.subscribe();
                        let me = self.clone();
                        joins.push(tokio::spawn(async move {
                            me.dispatch_one(&inv_c, node_id, tx_c, cancel_rx).await
                        }));
                    }
                    let mut should_stop = false;
                    for j in joins {
                        if let Ok(outcome) = j.await {
                            if !accumulate(&mut summary, &outcome, &inv.policy.failure_policy) {
                                should_stop = true;
                            }
                        }
                    }
                    if should_stop {
                        let _ = cancel_tx.send(());
                        break;
                    }
                }
            }
        }
        summary
    }

    async fn dispatch_one(
        self: Arc<Self>,
        inv: &FleetInvocation,
        node_id: NodeId,
        tx: mpsc::Sender<FleetEvent>,
        mut cancel_rx: broadcast::Receiver<()>,
    ) -> NodeOutcome {
        let _ = tx.send(FleetEvent::NodeStarted { node_id }).await;
        let req = DispatchRequest {
            node_id,
            tenant_id: inv.tenant_id.clone(),
            tool_name: inv.tool_name.clone(),
            args: inv.args.clone(),
            security_context_name: inv.security_context_name.clone(),
            user_seal_envelope: inv.user_seal_envelope.clone(),
            deadline: inv.policy.per_target_deadline,
            // A cancel, or a sibling's failure under FailFast, drops the
            // dispatch below; the edge is then told to stop.
            stop_if_abandoned: true,
        };
        let dispatch = self.dispatch.clone();
        let dispatch_fut = async move { dispatch.dispatch(req).await };

        let result = tokio::select! {
            r = dispatch_fut => r,
            _ = cancel_rx.recv() => Err(EdgeRouterError::EdgeDisconnected),
        };

        match result {
            Ok(res) => {
                let _ = tx
                    .send(FleetEvent::NodeCompleted {
                        node_id,
                        ok: res.ok,
                        exit_code: res.exit_code,
                        error_kind: if res.error_kind.is_empty() {
                            None
                        } else {
                            Some(res.error_kind)
                        },
                        error_message: if res.error_message.is_empty() {
                            None
                        } else {
                            Some(res.error_message)
                        },
                        result: res
                            .structured_result
                            .as_ref()
                            .map(crate::application::edge::prost_struct_to_json),
                        stdout: String::from_utf8_lossy(&res.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&res.stderr).into_owned(),
                    })
                    .await;
                NodeOutcome {
                    ok: res.ok,
                    timed_out: false,
                }
            }
            Err(EdgeRouterError::Timeout(_)) => {
                let _ = tx
                    .send(FleetEvent::NodeCompleted {
                        node_id,
                        ok: false,
                        exit_code: -1,
                        error_kind: Some("timeout".into()),
                        error_message: None,
                        result: None,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                    .await;
                NodeOutcome {
                    ok: false,
                    timed_out: true,
                }
            }
            Err(e) => {
                let _ = tx
                    .send(FleetEvent::NodeCompleted {
                        node_id,
                        ok: false,
                        exit_code: -1,
                        error_kind: Some("error".into()),
                        error_message: Some(e.to_string()),
                        result: None,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                    .await;
                NodeOutcome {
                    ok: false,
                    timed_out: false,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NodeOutcome {
    ok: bool,
    timed_out: bool,
}

/// Returns `true` to continue, `false` if `failure_policy` says abort.
fn accumulate(s: &mut FleetSummary, o: &NodeOutcome, fp: &FailurePolicy) -> bool {
    if o.ok {
        s.ok += 1;
    } else if o.timed_out {
        s.timed_out += 1;
    } else {
        s.err += 1;
    }
    let total_failures = s.err + s.timed_out;
    match fp {
        FailurePolicy::FailFast => o.ok,
        FailurePolicy::ContinueOnError => true,
        FailurePolicy::StopAfter(n) => total_failures < *n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::edge::fleet::cancel::{CancelFleetService, FleetCancelAuthority};
    use crate::domain::cluster::NodePeerStatus;
    use crate::domain::edge::{
        EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository,
    };
    use crate::infrastructure::aegis_cluster_proto::edge_command::Command as OutCmd;
    use crate::infrastructure::aegis_cluster_proto::EdgeCommand;
    use crate::infrastructure::edge::command_seal::tests::test_signer;
    use crate::infrastructure::edge::command_seal::verify_cancel;
    use crate::infrastructure::edge::EdgeConnectionRegistry;
    use std::time::Duration;

    /// The one edge these tests dispatch to.
    struct OneEdge(EdgeDaemon);

    #[async_trait::async_trait]
    impl EdgeDaemonRepository for OneEdge {
        async fn upsert(&self, _: &EdgeDaemon) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get(&self, id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
            Ok((&self.0.node_id == id).then(|| self.0.clone()))
        }
        async fn list_by_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![self.0.clone()])
        }
        async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![self.0.clone()])
        }
        async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
            Ok(())
        }
        async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_capabilities(
            &self,
            _: &NodeId,
            _: &EdgeCapabilities,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_public_key(&self, _: &NodeId, _: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn one_edge(tenant: &TenantId) -> OneEdge {
        OneEdge(EdgeDaemon {
            node_id: NodeId::new(),
            tenant_id: tenant.clone(),
            public_key: vec![0; 32],
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: "edge".into(),
        })
    }

    async fn next(commands: &mut mpsc::Receiver<EdgeCommand>) -> OutCmd {
        tokio::time::timeout(Duration::from_secs(5), commands.recv())
            .await
            .expect("the edge was sent nothing")
            .expect("the edge's stream closed")
            .command
            .expect("an empty command")
    }

    /// zaru ITEM-819 (ADR-117: a fleet cancel is broadcast to every
    /// in-flight per-node command): the host running the command is sent a
    /// cancel naming it. It used to be sent nothing, and ran on.
    #[tokio::test]
    async fn a_cancelled_fleet_command_is_cancelled_on_the_edge_running_it() {
        let tenant = TenantId::from_realm_slug("owner").unwrap();
        let edge = one_edge(&tenant);
        let node_id = edge.0.node_id;
        let streams = EdgeConnectionRegistry::new();
        let (to_edge, mut commands) = mpsc::channel(8);
        let _stream = streams.register(node_id, to_edge);
        let dispatch = DispatchToEdgeService::new(Arc::new(edge), streams.clone());
        dispatch.set_command_signer(test_signer());
        let fleets = FleetRegistry::new();
        let dispatcher = Arc::new(FleetDispatcher::new(Arc::new(dispatch), fleets.clone()));
        let fleet_command_id = FleetCommandId(uuid::Uuid::new_v4());
        let _events = dispatcher.spawn(FleetInvocation {
            fleet_command_id,
            tenant_id: tenant.clone(),
            tool_name: "cmd.run".into(),
            args: Struct::default(),
            security_context_name: "build".into(),
            user_seal_envelope: SealEnvelope::default(),
            resolved: vec![node_id],
            policy: FleetDispatchPolicy::default(),
        });
        let OutCmd::InvokeTool(running) = next(&mut commands).await else {
            panic!("the first command is not the tool call");
        };

        let service = CancelFleetService::new(fleets);
        assert!(
            service
                .cancel(fleet_command_id, FleetCancelAuthority::Tenant(&tenant))
                .await
        );
        let OutCmd::Cancel(cancel) = next(&mut commands).await else {
            panic!("the edge was sent something other than a cancel");
        };
        assert_eq!(cancel.command_id, running.command_id);
        assert_eq!(
            verify_cancel(
                Some(&test_signer().pinned_keys_document()),
                &node_id.to_string(),
                &cancel
            ),
            Ok(()),
            "the edge acts only on a sealed cancel"
        );
    }

    /// A call that is not a fleet's keeps running when its caller goes away:
    /// only a fleet command asks to be stopped with its caller.
    #[tokio::test]
    async fn a_dropped_call_that_is_not_a_fleets_is_left_to_finish() {
        let tenant = TenantId::from_realm_slug("owner").unwrap();
        let edge = one_edge(&tenant);
        let node_id = edge.0.node_id;
        let streams = EdgeConnectionRegistry::new();
        let (to_edge, mut commands) = mpsc::channel(8);
        let _stream = streams.register(node_id, to_edge);
        let dispatch = DispatchToEdgeService::new(Arc::new(edge), streams.clone());
        dispatch.set_command_signer(test_signer());
        let call = dispatch.dispatch(DispatchRequest {
            node_id,
            tenant_id: tenant,
            tool_name: "cmd.run".into(),
            args: Struct::default(),
            security_context_name: "build".into(),
            user_seal_envelope: SealEnvelope::default(),
            deadline: Duration::from_secs(60),
            stop_if_abandoned: false,
        });
        tokio::select! {
            _ = call => panic!("nothing answered the call"),
            sent = next(&mut commands) => assert!(matches!(sent, OutCmd::InvokeTool(_))),
        }
        let more = tokio::time::timeout(Duration::from_millis(200), commands.recv()).await;
        assert!(more.is_err(), "a dropped call sent the edge {more:?}");
    }

    #[test]
    fn fail_fast_aborts_on_first_failure() {
        let mut s = FleetSummary {
            ok: 0,
            err: 0,
            timed_out: 0,
            skipped: 0,
        };
        let cont = accumulate(
            &mut s,
            &NodeOutcome {
                ok: false,
                timed_out: false,
            },
            &FailurePolicy::FailFast,
        );
        assert!(!cont);
        assert_eq!(s.err, 1);
    }

    #[test]
    fn continue_on_error_does_not_abort() {
        let mut s = FleetSummary {
            ok: 0,
            err: 0,
            timed_out: 0,
            skipped: 0,
        };
        let cont = accumulate(
            &mut s,
            &NodeOutcome {
                ok: false,
                timed_out: false,
            },
            &FailurePolicy::ContinueOnError,
        );
        assert!(cont);
    }

    #[test]
    fn stop_after_n_failures_halts() {
        let mut s = FleetSummary {
            ok: 0,
            err: 0,
            timed_out: 0,
            skipped: 0,
        };
        let pol = FailurePolicy::StopAfter(2);
        assert!(accumulate(
            &mut s,
            &NodeOutcome {
                ok: false,
                timed_out: false
            },
            &pol
        ));
        assert!(!accumulate(
            &mut s,
            &NodeOutcome {
                ok: false,
                timed_out: false
            },
            &pol
        ));
    }
}
