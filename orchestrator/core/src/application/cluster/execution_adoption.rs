// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The `execution-adoption` duty (ADR-152 D5.7)
//!
//! The holder of the duty ends, at each tick, the unfinished executions of
//! every node this node's prober holds dead: its lease expired by the
//! database clock **and** it failed `probe_failures_to_suspect` consecutive
//! probes ([`PeerProber::suspects`], D1.4). A node whose lease expired but
//! which still answers is DB-partitioned and is never adopted from; a node
//! whose lease is live is never adopted from either.
//!
//! Each execution is ended as failed with
//! [`OWNER_LOST_FAILURE_REASON`](crate::domain::execution::OWNER_LOST_FAILURE_REASON),
//! or as cancelled when a cancel was asked for, in one fenced statement that
//! makes this process its owner at the next epoch; its terminal events are
//! published only when that statement took it. It is not resumed: its
//! container, model call and unflushed iteration died with its node, and
//! resuming mid-iteration would replay tool side effects. Its volumes are
//! intact in SeaweedFS; a caller that retries (Temporal, D5.8) starts a new
//! run.
//!
//! D1.4 asks for failed probes "from every live peer"; probe views are not
//! shared between nodes yet, so the holder's own view stands for them. With
//! the lease condition this never adopts from a node that renews.

use std::sync::Arc;

use chrono::Utc;

use crate::application::cluster::{OwnedExecutionCanceller, PeerProber};
use crate::application::execution::publish_execution_failure;
use crate::domain::cluster_membership::{DutyFence, ExecutionAdoptionRepository, NodeProcess};
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::ExecutionStatus;
use crate::infrastructure::event_bus::EventBus;

pub struct ExecutionAdoption {
    prober: Arc<PeerProber>,
    repository: Arc<dyn ExecutionAdoptionRepository>,
    me: NodeProcess,
    event_bus: Arc<EventBus>,
    canceller: Option<Arc<dyn OwnedExecutionCanceller>>,
}

impl ExecutionAdoption {
    pub fn new(
        prober: Arc<PeerProber>,
        repository: Arc<dyn ExecutionAdoptionRepository>,
        me: NodeProcess,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            prober,
            repository,
            me,
            event_bus,
            canceller: None,
        }
    }

    /// What cancels the runs below one adopted as cancelled.
    pub fn with_canceller(mut self, canceller: Arc<dyn OwnedExecutionCanceller>) -> Self {
        self.canceller = Some(canceller);
        self
    }

    /// One tick: adopt what every dead peer left. Returns how many
    /// executions this tick ended.
    pub async fn run_once(&self, fence: DutyFence) -> usize {
        let mut ended = 0;
        let mut cancelled = Vec::new();
        for dead in self.prober.suspects() {
            if dead == self.me.node_id {
                continue;
            }
            let unfinished = match self.repository.unfinished_of(dead).await {
                Ok(unfinished) => unfinished,
                Err(e) => {
                    tracing::warn!(node = %dead, error = %e, "Could not list a dead node's executions; next tick retries");
                    continue;
                }
            };
            for (mut execution, cancel_requested) in unfinished {
                let failed_iteration = execution.end_owner_lost(cancel_requested);
                match self
                    .repository
                    .adopt(&execution, dead, self.me, fence)
                    .await
                {
                    Ok(true) => {
                        ended += 1;
                        metrics::counter!("aegis_cluster_executions_adopted_total").increment(1);
                        tracing::info!(
                            execution_id = %execution.id,
                            dead_node = %dead,
                            status = ?execution.status,
                            "Adopted an execution of a dead node and ended it (not resumed)"
                        );
                        self.publish_end(&execution, failed_iteration);
                        if execution.status == ExecutionStatus::Cancelled {
                            cancelled.push((execution.tenant_id.clone(), execution.id));
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(execution_id = %execution.id, error = %e, "Could not adopt an execution of a dead node; next tick retries");
                    }
                }
            }
        }
        // The dead node carried the cancel out no further than its record.
        // After every end is written: a run below may be on a live node, and
        // asking it takes its time.
        if let Some(canceller) = &self.canceller {
            for (tenant_id, id) in cancelled {
                if let Err(e) = canceller.cancel_if_owned(&tenant_id, id).await {
                    tracing::warn!(execution_id = %id, error = %e, "The runs below an adopted, cancelled execution were not all cancelled");
                }
            }
        }
        ended
    }

    fn publish_end(
        &self,
        execution: &crate::domain::execution::Execution,
        failed_iteration: Option<u8>,
    ) {
        if execution.status == ExecutionStatus::Cancelled {
            self.event_bus
                .publish_execution_event(ExecutionEvent::ExecutionCancelled {
                    execution_id: execution.id,
                    agent_id: execution.agent_id,
                    reason: Some("cancel requested; its node died before it stopped".to_string()),
                    cancelled_at: execution.ended_at.unwrap_or_else(Utc::now),
                });
        } else {
            publish_execution_failure(
                &self.event_bus,
                execution,
                failed_iteration,
                execution.error.clone().unwrap_or_default(),
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::application::cluster::membership::tests::{join_request, FakeLeases};
    use crate::application::cluster::peer_prober::{FenceAnswer, PeerTransport, ProbeAnswer};
    use crate::application::cluster::{LeaseTiming, NodeMembership};
    use crate::domain::agent::AgentId;
    use crate::domain::cluster::NodeId;
    use crate::domain::cluster_membership::{
        ClusterDutyName, DutyEpoch, LeaseRenewal, LeaseSuperseded, NodeIncarnation, NodeJoin,
        NodeLease, NodeLeaseRepository,
    };
    use crate::domain::execution::{Execution, ExecutionId, ExecutionInput};
    use crate::domain::tenant::TenantId;
    use std::sync::Mutex;
    use std::time::Duration;

    /// The cluster's one other node: its lease has run out and it answers no
    /// probe.
    struct DeadPeer(NodeId);

    #[async_trait::async_trait]
    impl NodeLeaseRepository for DeadPeer {
        async fn join(&self, _: &NodeJoin) -> anyhow::Result<NodeIncarnation> {
            unreachable!()
        }
        async fn renew(
            &self,
            _: NodeProcess,
            _: Duration,
        ) -> anyhow::Result<Result<LeaseRenewal, LeaseSuperseded>> {
            unreachable!()
        }
        async fn leases(&self) -> anyhow::Result<Vec<NodeLease>> {
            Ok(vec![NodeLease {
                node_id: self.0,
                incarnation: NodeIncarnation(1),
                live: false,
                lease_expires_at: None,
                last_renewed_at: None,
                vrack_address: None,
                grpc_address: "b:50056".to_string(),
            }])
        }
    }

    #[async_trait::async_trait]
    impl PeerTransport for DeadPeer {
        async fn probe(&self, _: &str, _: NodeProcess) -> anyhow::Result<ProbeAnswer> {
            anyhow::bail!("connection refused")
        }
        async fn fence(&self, _: &str, _: NodeProcess, _: &str) -> anyhow::Result<FenceAnswer> {
            unreachable!()
        }
    }

    /// The duty over `repository`, on a node whose one peer is dead.
    pub(crate) async fn beside_a_dead_node(
        repository: Arc<dyn ExecutionAdoptionRepository>,
        event_bus: Arc<EventBus>,
    ) -> ExecutionAdoption {
        let dead = Arc::new(DeadPeer(NodeId::new()));
        let me = NodeMembership::join(
            Arc::new(FakeLeases::default()),
            join_request(NodeId::new()),
            LeaseTiming::default(),
        )
        .await
        .unwrap();
        let process = me.process();
        let prober = PeerProber::new(me, dead.clone(), dead.clone(), Duration::from_secs(1), 1);
        prober.refresh_peers().await.unwrap();
        prober.probe_round().await;
        assert_eq!(prober.suspects(), vec![dead.0]);
        ExecutionAdoption::new(Arc::new(prober), repository, process, event_bus)
    }

    /// The duty as its holder has it.
    pub(crate) fn held() -> DutyFence {
        DutyFence::Leased {
            duty: ClusterDutyName::EXECUTION_ADOPTION,
            epoch: DutyEpoch(1),
        }
    }

    /// What the dead node left, each with whether a cancel was asked for.
    struct Left(Vec<(Execution, bool)>);

    #[async_trait::async_trait]
    impl ExecutionAdoptionRepository for Left {
        async fn unfinished_of(&self, _: NodeId) -> anyhow::Result<Vec<(Execution, bool)>> {
            Ok(self.0.clone())
        }
        async fn adopt(
            &self,
            _: &Execution,
            _: NodeId,
            _: NodeProcess,
            _: DutyFence,
        ) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    #[derive(Default)]
    struct Asked(Mutex<Vec<(TenantId, ExecutionId)>>);

    #[async_trait::async_trait]
    impl OwnedExecutionCanceller for Asked {
        async fn cancel_if_owned(
            &self,
            tenant_id: &TenantId,
            execution_id: ExecutionId,
        ) -> anyhow::Result<bool> {
            self.0
                .lock()
                .unwrap()
                .push((tenant_id.clone(), execution_id));
            Ok(true)
        }
    }

    fn running(tenant: &TenantId) -> Execution {
        let input = ExecutionInput {
            intent: Some("work".to_string()),
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let context = "aegis-system-operator".to_string();
        let mut run = Execution::new(AgentId::new(), input, 1, context);
        run.tenant_id = tenant.clone();
        run.start();
        run
    }

    /// A cancel its dead owner no longer carried out reaches the runs below:
    /// they are cancelled once the run is adopted as cancelled. For one adopted
    /// as failed nothing is asked here: whoever hears its end does that.
    #[tokio::test]
    async fn the_runs_below_one_adopted_as_cancelled_are_cancelled() {
        let tenant = TenantId::for_consumer_user("adopted-cancel").unwrap();
        let (cancelled, lost) = (running(&tenant), running(&tenant));
        let asked = Arc::new(Asked::default());
        let left = Arc::new(Left(vec![(cancelled.clone(), true), (lost, false)]));
        let adoption = beside_a_dead_node(left, Arc::new(EventBus::new(16)))
            .await
            .with_canceller(asked.clone());

        let ended = adoption.run_once(held()).await;

        assert_eq!(ended, 2);
        assert_eq!(*asked.0.lock().unwrap(), vec![(tenant, cancelled.id)]);
    }
}
