// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §B — handle the bidi `ConnectEdge` stream.
//!
//! `ConnectEdgeService::handle_stream` is invoked by the gRPC handler after
//! it reads the first inbound `EdgeEvent`. Responsibilities:
//!   1. Verify the first message is `Hello` and carries a valid
//!      `SealNodeEnvelope`.
//!   2. Register the outbound sender in `EdgeConnectionRegistry` (auto-
//!      deregisters on drop).
//!   3. Update the edge's `connection` to `Connected`.
//!   4. Drive the inbound event loop: route `CommandResult`/`CommandProgress`
//!      to `PendingEdgeCalls`; persist `CapabilityUpdate`; update heartbeats.

use anyhow::{anyhow, Result};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::{Stream, StreamExt};
use tonic::Streaming;
use uuid::Uuid;

use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{EdgeCapabilities, EdgeDaemonRepository, EdgeStatus};
use crate::domain::shared_kernel::NodeId;
use crate::infrastructure::aegis_cluster_proto::{
    edge_event::Event as InboundEvent, EdgeCommand, EdgeEvent,
};
use crate::infrastructure::cluster::node_envelope::{EdgeDaemonKeys, NodeEnvelopeVerifier};
use crate::infrastructure::edge::EdgeConnectionRegistry;

pub struct ConnectEdgeService {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    registry: EdgeConnectionRegistry,
    envelope_verifier: Arc<NodeEnvelopeVerifier>,
    /// On a production cluster member's Relay Coordinator (ADR-152 D8): the
    /// record of which member holds each stream, and this member.
    ownership: Option<(
        Arc<dyn crate::infrastructure::edge::EdgeStreamOwners>,
        NodeId,
    )>,
    /// How often a held stream re-reads its edge when no event arrives
    /// (ADR-117 §C): a revoke on any process ends it within this.
    enrollment_recheck: std::time::Duration,
}

/// Default for [`ConnectEdgeService::with_enrollment_recheck`].
pub const ENROLLMENT_RECHECK: std::time::Duration = std::time::Duration::from_secs(15);

impl ConnectEdgeService {
    pub fn new(
        edge_repo: Arc<dyn EdgeDaemonRepository>,
        registry: EdgeConnectionRegistry,
        envelope_verifier: Arc<NodeEnvelopeVerifier>,
    ) -> Self {
        Self {
            edge_repo,
            registry,
            envelope_verifier,
            ownership: None,
            enrollment_recheck: ENROLLMENT_RECHECK,
        }
    }

    /// How often a held stream re-checks, between events, that its edge is
    /// still enrolled (not revoked).
    pub fn with_enrollment_recheck(mut self, every: std::time::Duration) -> Self {
        self.enrollment_recheck = every;
        self
    }

    /// ADR-152 D8: record each stream this process holds as `member`'s.
    pub fn with_stream_ownership(
        mut self,
        owners: Arc<dyn crate::infrastructure::edge::EdgeStreamOwners>,
        member: NodeId,
    ) -> Self {
        self.ownership = Some((owners, member));
        self
    }

    pub fn registry(&self) -> &EdgeConnectionRegistry {
        &self.registry
    }

    pub async fn handle_stream(
        &self,
        first: EdgeEvent,
        mut rest: Streaming<EdgeEvent>,
        cmd_tx: mpsc::Sender<EdgeCommand>,
    ) -> Result<()> {
        let hello = match first.event {
            Some(InboundEvent::Hello(h)) => h,
            _ => return Err(anyhow!("first ConnectEdge message must be Hello")),
        };
        let envelope = hello
            .envelope
            .ok_or_else(|| anyhow!("Hello missing SealNodeEnvelope"))?;

        // The stream belongs to the edge whose envelope opens: token signed
        // by the cluster's Transit key, Hello signed by the key that edge
        // enrolled, fresh and not replayed.
        let token = self
            .envelope_verifier
            .open(&envelope, &EdgeDaemonKeys(self.edge_repo.clone()))
            .await
            .map_err(|e| anyhow!("Hello refused: {e}"))?;
        let node_id = token.node_id;
        let edge = self
            .edge_repo
            .get(&node_id)
            .await?
            .ok_or_else(|| anyhow!("unknown edge {node_id}"))?;
        if token
            .tenant_id
            .as_deref()
            .is_some_and(|tid| tid != edge.tenant_id.as_str())
        {
            return Err(anyhow!(
                "Hello refused: the token binds edge {node_id} to another tenant"
            ));
        }
        if edge.status == NodePeerStatus::Unhealthy {
            // Allow connection but mark active on first heartbeat.
        }

        // Persist any capabilities advertised in Hello (preserve server-side
        // tags), before the edge can be sent a command: a dispatch reads from
        // them what this daemon supports (zaru ITEM-818).
        if let Some(caps_proto) = hello.capabilities {
            let mut caps: EdgeCapabilities = proto_caps_to_domain(&caps_proto);
            caps.tags = edge.capabilities.tags.clone();
            self.edge_repo.update_capabilities(&node_id, &caps).await?;
        }

        // The registry holds the only strong sender, so evicting it closes
        // the daemon's outbound stream; this task keeps a weak one only.
        let outbound = cmd_tx.downgrade();
        let _guard = self.registry.register(node_id, cmd_tx);
        tracing::info!(node_id = %node_id, "edge connected");
        // ADR-152 D8: the cluster learns which member holds this stream.
        let stream_id = Uuid::new_v4();
        if let Some((owners, member)) = &self.ownership {
            if let Err(e) = owners.record(node_id, *member, stream_id).await {
                tracing::warn!(error = %e, node_id = %node_id, "could not record the edge stream's member");
            }
        }

        let driven = self.drive(node_id, &mut rest, outbound).await;
        if let Some((owners, _)) = &self.ownership {
            if let Err(e) = owners.release(node_id, stream_id).await {
                tracing::warn!(error = %e, node_id = %node_id, "could not release the edge stream's record");
            }
        }
        // Guard drops here, deregistering and resolving pending oneshots.
        driven
    }

    /// Drive a held stream's inbound events until the daemon closes it, it
    /// errors, or the edge is revoked (ADR-117 §C; DEC-117 clause 4, zaru
    /// ITEM-1475). Revoke marks the edge Revoked and evicts the registry's
    /// sender. The edge is re-checked before every event and every
    /// `enrollment_recheck`, so a stream held by a process whose registry
    /// revoke never reached (the relay, ADR-152 D8) ends too. A key rotation
    /// keeps the live stream (DEC-117 clause 6, CLAUSE-935).
    pub(crate) async fn drive<S>(
        &self,
        node_id: NodeId,
        mut rest: S,
        outbound: mpsc::WeakSender<EdgeCommand>,
    ) -> Result<()>
    where
        S: Stream<Item = Result<EdgeEvent, tonic::Status>> + Unpin,
    {
        let mut recheck = tokio::time::interval(self.enrollment_recheck);
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                msg = rest.next() => match msg {
                    None => return Ok(()),
                    Some(Err(e)) => {
                        tracing::warn!(error = %e, node_id = %node_id, "edge stream error");
                        return Ok(());
                    }
                    Some(Ok(ev)) => {
                        if !self.still_enrolled(&node_id, &outbound).await {
                            return Ok(());
                        }
                        self.handle_event(node_id, ev).await?;
                    }
                },
                _ = recheck.tick() => {
                    if !self.still_enrolled(&node_id, &outbound).await {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// True while the stream's sender is registered and the edge is enrolled.
    /// A key rotation leaves it enrolled. A status that cannot be read ends
    /// the stream: the daemon reconnects, and its Hello is verified afresh.
    async fn still_enrolled(
        &self,
        node_id: &NodeId,
        outbound: &mpsc::WeakSender<EdgeCommand>,
    ) -> bool {
        if outbound.upgrade().is_none() {
            tracing::info!(node_id = %node_id, "edge stream evicted; closing it");
            return false;
        }
        match self.edge_repo.edge_status(node_id).await {
            Ok(Some(EdgeStatus::Enrolled)) => true,
            Ok(Some(EdgeStatus::Revoked { .. })) | Ok(None) => {
                tracing::info!(node_id = %node_id, "edge revoked; closing its stream");
                false
            }
            Err(e) => {
                tracing::warn!(error = %e, node_id = %node_id, "could not re-check the edge; closing its stream");
                false
            }
        }
    }

    async fn handle_event(&self, node_id: NodeId, ev: EdgeEvent) -> Result<()> {
        let Some(event) = ev.event else {
            return Ok(());
        };
        match event {
            InboundEvent::Hello(_) => {
                // Hello can only be the first message.
                return Err(anyhow!("unexpected Hello mid-stream"));
            }
            InboundEvent::Heartbeat(_h) => {
                // Persist `last_heartbeat_at = NOW()` and `status = active` in
                // a single UPDATE so the operator UX can render an accurate
                // "last seen" timestamp. Previously the handler only touched
                // `status`, leaving `last_heartbeat_at` permanently null on
                // every connected daemon.
                let _ = self.edge_repo.record_heartbeat(&node_id).await;
            }
            InboundEvent::CommandResult(r) => {
                let cid =
                    Uuid::parse_str(&r.command_id).map_err(|_| anyhow!("invalid command_id"))?;
                if let Some(result) = r.result {
                    self.registry.pending().complete(&cid, result);
                }
            }
            InboundEvent::CommandProgress(_p) => {
                // Streaming progress — currently observable only via the gRPC
                // result stream when an SSE bridge is wired (slice 5).
            }
            InboundEvent::CapabilityUpdate(u) => {
                if let Some(caps_proto) = u.capabilities {
                    let mut caps = proto_caps_to_domain(&caps_proto);
                    // Preserve server-side tags.
                    if let Ok(Some(current)) = self.edge_repo.get(&node_id).await {
                        caps.tags = current.capabilities.tags;
                    }
                    // Not stored, they do not end the stream: the daemon's
                    // next Hello sends them again.
                    if let Err(e) = self.edge_repo.update_capabilities(&node_id, &caps).await {
                        tracing::warn!(error = %e, node_id = %node_id, "could not store the edge's capabilities");
                    }
                }
            }
        }
        Ok(())
    }
}

fn proto_caps_to_domain(
    p: &crate::infrastructure::aegis_cluster_proto::EdgeCapabilities,
) -> EdgeCapabilities {
    EdgeCapabilities {
        os: p.os.clone(),
        arch: p.arch.clone(),
        local_tools: p.local_tools.clone(),
        mount_points: p.mount_points.clone(),
        custom_labels: p.custom_labels.clone(),
        tags: vec![], // ignored from daemon; server is source of truth
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    //! Regression: ADR-117 §B — `Heartbeat` event handling.
    //!
    //! Bug: `handle_event::Heartbeat` only updated `status` and never touched
    //! `last_heartbeat_at`, so `edge_daemons.last_heartbeat_at` stayed `null`
    //! forever even when the bidi stream was open and heartbeats were
    //! arriving. Zaru's UI rendered "Last seen = —" and the wifi-cross icon
    //! for every connected daemon. The fix swaps the call to
    //! `record_heartbeat`, which stamps `NOW()` AND forces `status = active`
    //! in a single UPDATE.
    use super::*;
    use crate::domain::edge::{
        EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeStatus,
    };
    use crate::domain::shared_kernel::TenantId;
    use crate::infrastructure::aegis_cluster_proto::{
        edge_event::Event as InboundEvent, EdgeEvent, HeartbeatEvent,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use tokio::sync::Mutex;

    /// In-memory `EdgeDaemonRepository` that records every `record_heartbeat`
    /// call, including a stamped timestamp, so the test can assert the bug
    /// is gone.
    struct RecordingRepo {
        edges: Mutex<HashMap<NodeId, EdgeDaemon>>,
        heartbeats: Mutex<u32>,
        /// Edges revoked, with when: their rows are kept, as the Postgres
        /// store keeps them (DEC-97 clause 7).
        revoked: Mutex<HashMap<NodeId, chrono::DateTime<chrono::Utc>>>,
        /// Whether storing an edge's capabilities fails.
        refuses_capabilities: bool,
    }

    impl RecordingRepo {
        fn new(seed: EdgeDaemon) -> Self {
            let mut m = HashMap::new();
            m.insert(seed.node_id, seed);
            Self {
                edges: Mutex::new(m),
                heartbeats: Mutex::new(0),
                revoked: Mutex::new(HashMap::new()),
                refuses_capabilities: false,
            }
        }
    }

    #[async_trait]
    impl EdgeDaemonRepository for RecordingRepo {
        async fn update_public_key(
            &self,
            node_id: &crate::domain::shared_kernel::NodeId,
            key: &[u8],
        ) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(node_id) {
                e.public_key = key.to_vec();
            }
            Ok(())
        }
        async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()> {
            self.edges.lock().await.insert(edge.node_id, edge.clone());
            Ok(())
        }
        async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
            Ok(self.edges.lock().await.get(node_id).cloned())
        }
        async fn list_by_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![])
        }
        async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![])
        }
        async fn update_status(&self, id: &NodeId, status: NodePeerStatus) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.status = status;
            }
            Ok(())
        }
        async fn record_heartbeat(&self, id: &NodeId) -> anyhow::Result<()> {
            *self.heartbeats.lock().await += 1;
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.last_heartbeat_at = Some(chrono::Utc::now());
                e.status = NodePeerStatus::Active;
            }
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
            anyhow::ensure!(!self.refuses_capabilities, "the store is away");
            Ok(())
        }
        async fn delete(&self, node_id: &NodeId) -> anyhow::Result<()> {
            self.edges.lock().await.remove(node_id);
            Ok(())
        }
        async fn edge_status(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeStatus>> {
            if let Some(at) = self.revoked.lock().await.get(node_id) {
                return Ok(Some(EdgeStatus::Revoked { at: *at }));
            }
            Ok(self
                .edges
                .lock()
                .await
                .get(node_id)
                .map(|_| EdgeStatus::Enrolled))
        }
        async fn revoke(
            &self,
            node_id: &NodeId,
            _tokens_valid_until: chrono::DateTime<chrono::Utc>,
        ) -> anyhow::Result<()> {
            self.revoked
                .lock()
                .await
                .insert(*node_id, chrono::Utc::now());
            Ok(())
        }
    }

    fn seed_edge(node_id: NodeId) -> EdgeDaemon {
        EdgeDaemon {
            node_id,
            tenant_id: TenantId::new("t-test").unwrap(),
            public_key: vec![0u8; 32],
            capabilities: EdgeCapabilities::default(),
            // Start `unhealthy` so the test can also pin that an inbound
            // heartbeat snaps the row back to `active`.
            status: NodePeerStatus::Unhealthy,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: "test-host".to_string(),
        }
    }

    /// Regression: an inbound `Heartbeat` event MUST persist
    /// `last_heartbeat_at` and reset `status` to `active`. Before this fix
    /// the handler only invoked `update_status`, leaving
    /// `last_heartbeat_at` permanently null and Zaru's "Last seen" cell
    /// stuck on `—`.
    #[tokio::test]
    async fn heartbeat_event_persists_last_seen_and_marks_active() {
        let node_id = NodeId::new();
        let repo = Arc::new(RecordingRepo::new(seed_edge(node_id)));
        let svc = ConnectEdgeService::new(
            repo.clone(),
            EdgeConnectionRegistry::new(),
            Arc::new(NodeEnvelopeVerifier::new(
                Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
                "unused".to_string(),
            )),
        );

        let ev = EdgeEvent {
            event: Some(InboundEvent::Heartbeat(HeartbeatEvent {
                envelope: None,
                active_invocations: 0,
            })),
        };
        svc.handle_event(node_id, ev)
            .await
            .expect("heartbeat handler must not error");

        // record_heartbeat called exactly once.
        assert_eq!(*repo.heartbeats.lock().await, 1);

        let stored = repo.get(&node_id).await.unwrap().unwrap();
        assert!(
            stored.last_heartbeat_at.is_some(),
            "last_heartbeat_at must be stamped after a Heartbeat event \
             — Zaru renders this as the host's 'Last seen' timestamp"
        );
        assert_eq!(
            stored.status,
            NodePeerStatus::Active,
            "an inbound heartbeat must reset status to Active so a daemon \
             that briefly went unhealthy recovers without manual intervention"
        );
    }

    /// Capabilities that could not be stored are named in the log with their
    /// edge and the reason, and the daemon's stream goes on.
    #[test]
    fn capabilities_that_are_not_stored_are_logged_and_the_stream_goes_on() {
        let node_id = NodeId::new();
        let mut repo = RecordingRepo::new(seed_edge(node_id));
        repo.refuses_capabilities = true;
        let svc = ConnectEdgeService::new(
            Arc::new(repo),
            EdgeConnectionRegistry::new(),
            Arc::new(NodeEnvelopeVerifier::new(
                Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
                "unused".to_string(),
            )),
        );
        let mut event = InboundEvent::CapabilityUpdate(Default::default());
        if let InboundEvent::CapabilityUpdate(update) = &mut event {
            update.capabilities = Some(Default::default());
        }

        let (handled, logs) = crate::presentation::test_log_capture::capture_logs(
            svc.handle_event(node_id, EdgeEvent { event: Some(event) }),
        );

        assert!(handled.is_ok(), "{handled:?}");
        assert!(
            logs.contains("could not store the edge's capabilities"),
            "{logs}"
        );
        assert!(logs.contains("the store is away"), "{logs}");
        assert!(logs.contains(&node_id.to_string()), "{logs}");
    }

    // ── ADR-117 §C: a held stream ends when its edge stops being enrolled ──
    //
    // Regression for zaru ITEM-1475. The stream task kept its own copy of the
    // outbound sender, so evicting the registry's copy never closed the
    // daemon's stream, and the inbound loop never re-read the edge, so a
    // revoked edge kept handling events. In production the relay process
    // holds the stream (ADR-152 D8) and revoke runs elsewhere, so eviction
    // alone never reaches it: the stream itself re-checks the edge's status.
    // A key rotation keeps the live stream (DEC-117 clause 6, CLAUSE-935).

    use crate::application::edge::revoke_edge::RevokeEdgeService;
    use std::time::Duration;
    use tokio_stream::wrappers::ReceiverStream;

    type Inbound = mpsc::Sender<Result<EdgeEvent, tonic::Status>>;

    fn heartbeat() -> Result<EdgeEvent, tonic::Status> {
        Ok(EdgeEvent {
            event: Some(InboundEvent::Heartbeat(HeartbeatEvent {
                envelope: None,
                active_invocations: 0,
            })),
        })
    }

    /// A stream past its Hello, held the way `handle_stream` holds it: the
    /// registry owns the only outbound sender, the driver a weak one.
    async fn hold_stream(
        repo: Arc<RecordingRepo>,
        registry: EdgeConnectionRegistry,
        node_id: NodeId,
        recheck: Duration,
    ) -> (
        Inbound,
        mpsc::Receiver<EdgeCommand>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let svc = Arc::new(
            ConnectEdgeService::new(
                repo.clone(),
                registry.clone(),
                Arc::new(NodeEnvelopeVerifier::new(
                    Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
                    "unused".to_string(),
                )),
            )
            .with_enrollment_recheck(recheck),
        );
        let (cmd_tx, cmd_rx) = mpsc::channel::<EdgeCommand>(4);
        let (in_tx, in_rx) = mpsc::channel(4);
        let outbound = cmd_tx.downgrade();
        let guard = registry.register(node_id, cmd_tx);
        let driver = tokio::spawn(async move {
            let _guard = guard;
            svc.drive(node_id, ReceiverStream::new(in_rx), outbound)
                .await
        });
        (in_tx, cmd_rx, driver)
    }

    async fn heartbeats_reach(repo: &RecordingRepo, n: u32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while *repo.heartbeats.lock().await < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("heartbeat handled");
    }

    #[tokio::test]
    async fn revoking_an_edge_closes_its_outbound_and_ends_its_held_stream() {
        let node_id = NodeId::new();
        let repo = Arc::new(RecordingRepo::new(seed_edge(node_id)));
        let registry = EdgeConnectionRegistry::new();
        let (inbound, mut outbound, driver) = hold_stream(
            repo.clone(),
            registry.clone(),
            node_id,
            Duration::from_secs(3600),
        )
        .await;
        inbound.send(heartbeat()).await.unwrap();
        heartbeats_reach(&repo, 1).await;

        RevokeEdgeService::new(repo.clone(), registry.clone())
            .revoke(&TenantId::new("t-test").unwrap(), node_id)
            .await
            .expect("revoke");

        let closed = tokio::time::timeout(Duration::from_secs(5), outbound.recv())
            .await
            .expect("the daemon's outbound stream must close when its edge is revoked");
        assert!(closed.is_none());

        // The daemon keeps its inbound open and sends again: that event is
        // refused and the stream ends.
        let _ = inbound.send(heartbeat()).await;
        let ended = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("a revoked edge's stream must end");
        assert!(ended.unwrap().is_ok());
        assert_eq!(
            *repo.heartbeats.lock().await,
            1,
            "no event from a revoked edge may be handled"
        );
        assert!(!registry.is_connected(&node_id));
        // Revoke marks the edge Revoked and keeps its row (DEC-97 clause 7).
        assert!(matches!(
            repo.edge_status(&node_id).await.unwrap(),
            Some(EdgeStatus::Revoked { .. })
        ));
        assert!(repo.get(&node_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_stream_held_by_another_process_ends_when_its_edge_is_revoked() {
        let node_id = NodeId::new();
        let repo = Arc::new(RecordingRepo::new(seed_edge(node_id)));
        // The relay holds the stream; revoke runs on a process whose registry
        // never held its sender (ADR-152 D8).
        let relay = EdgeConnectionRegistry::new();
        let (inbound, mut outbound, driver) = hold_stream(
            repo.clone(),
            relay.clone(),
            node_id,
            Duration::from_millis(20),
        )
        .await;
        inbound.send(heartbeat()).await.unwrap();
        heartbeats_reach(&repo, 1).await;

        RevokeEdgeService::new(repo.clone(), EdgeConnectionRegistry::new())
            .revoke(&TenantId::new("t-test").unwrap(), node_id)
            .await
            .expect("revoke");

        let ended = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the relay's stream must end without waiting for another event");
        assert!(ended.unwrap().is_ok());
        let closed = tokio::time::timeout(Duration::from_secs(5), outbound.recv())
            .await
            .expect("the daemon's outbound stream must close");
        assert!(closed.is_none());
        assert!(!relay.is_connected(&node_id));
        drop(inbound);
    }

    /// DEC-117 clause 6 (CLAUSE-935): a key rotation keeps the live stream.
    #[tokio::test]
    async fn rotating_an_edge_key_keeps_the_live_stream() {
        let node_id = NodeId::new();
        let repo = Arc::new(RecordingRepo::new(seed_edge(node_id)));
        let registry = EdgeConnectionRegistry::new();
        let (inbound, _outbound, driver) = hold_stream(
            repo.clone(),
            registry.clone(),
            node_id,
            Duration::from_millis(10),
        )
        .await;
        inbound.send(heartbeat()).await.unwrap();
        heartbeats_reach(&repo, 1).await;

        repo.update_public_key(&node_id, &[7u8; 32]).await.unwrap();
        // Several re-checks pass after the rotation, and events still flow.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !driver.is_finished(),
            "a key rotation must keep the live stream"
        );
        inbound.send(heartbeat()).await.unwrap();
        heartbeats_reach(&repo, 2).await;
        assert!(registry.is_connected(&node_id));

        drop(inbound);
        let ended = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the stream ends when the daemon closes it");
        assert!(ended.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_stream_whose_edge_stays_enrolled_keeps_handling_events() {
        let node_id = NodeId::new();
        let repo = Arc::new(RecordingRepo::new(seed_edge(node_id)));
        let registry = EdgeConnectionRegistry::new();
        let (inbound, _outbound, driver) = hold_stream(
            repo.clone(),
            registry.clone(),
            node_id,
            Duration::from_millis(10),
        )
        .await;
        inbound.send(heartbeat()).await.unwrap();
        heartbeats_reach(&repo, 1).await;
        // Several re-checks pass while the edge stays enrolled.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!driver.is_finished());
        inbound.send(heartbeat()).await.unwrap();
        heartbeats_reach(&repo, 2).await;
        assert!(registry.is_connected(&node_id));

        drop(inbound);
        let ended = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the stream ends when the daemon closes it");
        assert!(ended.unwrap().is_ok());
    }
}
