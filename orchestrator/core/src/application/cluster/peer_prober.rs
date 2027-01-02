// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Peer probing over vRack (ADR-152 D1.3, D1.4)
//!
//! Every second each node probes every peer it knows from `cluster_nodes`
//! with the `Probe` RPC over the private network, and counts each peer's
//! consecutive failures. The answer of a peer that does answer carries its
//! incarnation, its state and its last renewal as it saw it.
//!
//! The probe is the arbiter of *death*, and only together with the lease:
//! a peer is a death suspect here when it has failed
//! `probe_failures_to_suspect` (default 5) consecutive probes **and** its
//! lease has run out by the database clock. A peer whose lease ran out but
//! which answers is DB-partitioned, not dead. A PlanetScale fail-over
//! expires every lease at once and leaves every probe green, so nobody is a
//! suspect; an isolated vRack link leaves leases green, so nobody is a
//! suspect either. What is done with a suspect (adoption, D5.7) is not this
//! module's.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::time::Instant;

use crate::application::cluster::membership::NodeMembership;
use crate::domain::cluster::NodeId;
use crate::domain::cluster_membership::{
    MemberState, NodeIncarnation, NodeLease, NodeLeaseRepository, NodeProcess,
};

/// Default probe interval (ADR-152 D1.3).
pub const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// Default `probe_failures_to_suspect` (ADR-152 D1.4).
pub const DEFAULT_PROBE_FAILURES_TO_SUSPECT: u32 = 5;
/// The peer list is re-read from `cluster_nodes` every this many rounds,
/// so the database is not on the probe's per-second path.
const ROUNDS_PER_PEER_REFRESH: u32 = 10;
/// How long this node's own secret store may be lost, while a peer's
/// answers, before the node is unfit: longer than the store's restart.
const SECRET_STORE_LOST_AFTER: Duration = Duration::from_secs(30);

/// What a peer answered.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeAnswer {
    pub node_id: NodeId,
    pub incarnation: NodeIncarnation,
    pub state: MemberState,
    pub last_renewed_at: Option<DateTime<Utc>>,
    /// The peer's own secret store answers it and is unlocked. False also
    /// from a peer that runs none or does not say.
    pub secret_store_answers: bool,
}

/// An unbroken run of rounds: its first and its last.
type Run = Mutex<Option<(Instant, Instant)>>;

/// What a peer answered a fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FenceAnswer {
    pub fenced: bool,
    pub incarnation: NodeIncarnation,
}

/// The wire to a peer's `NodeClusterService`.
#[async_trait::async_trait]
pub trait PeerTransport: Send + Sync {
    /// Probe the peer at `address` (`host:port`) as `from`.
    async fn probe(&self, address: &str, from: NodeProcess) -> anyhow::Result<ProbeAnswer>;

    /// Fence `target` at `address`.
    async fn fence(
        &self,
        address: &str,
        target: NodeProcess,
        reason: &str,
    ) -> anyhow::Result<FenceAnswer>;
}

/// This node's view of one peer.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerView {
    pub address: String,
    pub consecutive_failures: u32,
    pub last_answer: Option<ProbeAnswer>,
    /// The peer's lease by the database clock, as last read.
    pub lease_live: bool,
}

/// Probes the peers and keeps the view.
pub struct PeerProber {
    membership: Arc<NodeMembership>,
    leases: Arc<dyn NodeLeaseRepository>,
    transport: Arc<dyn PeerTransport>,
    interval: Duration,
    failures_to_suspect: u32,
    view: Mutex<HashMap<NodeId, PeerView>>,
    /// The rounds in which this node's lease had run out while a peer that
    /// answered held its own.
    cut_off: Run,
    /// Whether this node's own secret store answers; None where it runs none.
    secret_store: Option<Arc<AtomicBool>>,
    /// The rounds in which that store was lost while a peer's answered.
    store_lost: Run,
}

impl PeerProber {
    pub fn new(
        membership: Arc<NodeMembership>,
        leases: Arc<dyn NodeLeaseRepository>,
        transport: Arc<dyn PeerTransport>,
        interval: Duration,
        failures_to_suspect: u32,
    ) -> Self {
        Self {
            membership,
            leases,
            transport,
            interval,
            failures_to_suspect: failures_to_suspect.max(1),
            view: Mutex::new(HashMap::new()),
            cut_off: Mutex::new(None),
            secret_store: None,
            store_lost: Mutex::new(None),
        }
    }

    /// Judge this node also by its own secret store, whose last answer
    /// `answers` holds.
    pub fn with_secret_store(mut self, answers: Arc<AtomicBool>) -> Self {
        self.secret_store = Some(answers);
        self
    }

    /// Re-read the peers from `cluster_nodes`: new peers join the view with
    /// no failures, departed ones leave it, and every lease is refreshed.
    pub async fn refresh_peers(&self) -> anyhow::Result<()> {
        let me = self.membership.process().node_id;
        let leases: Vec<NodeLease> = self.leases.leases().await?;
        let mut view = self.lock();
        view.retain(|id, _| leases.iter().any(|l| l.node_id == *id));
        for lease in leases.into_iter().filter(|l| l.node_id != me) {
            let entry = view.entry(lease.node_id).or_insert_with(|| PeerView {
                address: lease.grpc_address.clone(),
                consecutive_failures: 0,
                last_answer: None,
                lease_live: lease.live,
            });
            entry.address = lease.grpc_address;
            entry.lease_live = lease.live;
        }
        Ok(())
    }

    /// Probe every peer once, at once, each bounded by the probe interval.
    pub async fn probe_round(&self) {
        let me = self.membership.process();
        let peers: Vec<(NodeId, String)> = self
            .lock()
            .iter()
            .map(|(id, v)| (*id, v.address.clone()))
            .collect();
        let probes = peers.into_iter().map(|(id, address)| {
            let transport = self.transport.clone();
            let interval = self.interval;
            async move {
                let answer =
                    match tokio::time::timeout(interval, transport.probe(&address, me)).await {
                        Ok(Ok(answer)) if answer.node_id == id => Ok(answer),
                        Ok(Ok(answer)) => Err(anyhow::anyhow!(
                            "{address} answered as node {}, not {id}",
                            answer.node_id
                        )),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(anyhow::anyhow!("no answer within {interval:?}")),
                    };
                (id, answer)
            }
        });
        let results = futures::future::join_all(probes).await;
        let mut view = self.lock();
        for (id, result) in results {
            let Some(peer) = view.get_mut(&id) else {
                continue;
            };
            match result {
                Ok(answer) => {
                    peer.consecutive_failures = 0;
                    peer.last_answer = Some(answer);
                }
                Err(e) => {
                    peer.consecutive_failures = peer.consecutive_failures.saturating_add(1);
                    metrics::counter!("aegis_cluster_probe_failures_total").increment(1);
                    if peer.consecutive_failures == self.failures_to_suspect {
                        tracing::warn!(peer = %id, error = %e, failures = peer.consecutive_failures, "Peer stopped answering probes");
                    }
                }
            }
        }
        let a_peer_says = |what: fn(&ProbeAnswer) -> bool| {
            view.values().any(|peer| {
                peer.consecutive_failures == 0 && peer.last_answer.as_ref().is_some_and(what)
            })
        };
        // A peer that is not fenced has renewed within its lease, so the
        // database answers it.
        let a_peer_renews = a_peer_says(|answer| answer.state != MemberState::Fenced);
        let a_peer_has_secrets = a_peer_says(|answer| answer.secret_store_answers);
        drop(view);
        note(
            &self.cut_off,
            a_peer_renews && self.membership.state() == MemberState::Fenced,
        );
        let store_lost = self
            .secret_store
            .as_ref()
            .is_some_and(|answers| !answers.load(Ordering::Relaxed));
        note(&self.store_lost, a_peer_has_secrets && store_lost);
    }

    /// Why this node, and not every node, should get no requests, or `None`
    /// (ADR-152 D6, D9.2):
    ///
    /// - `fenced`: a peer fenced it or a newer process replaced it;
    /// - `draining`: it is stopping, or an operator drains it;
    /// - `database_unreachable_from_this_node`: its lease has run out, and
    ///   for a whole lease more its rounds found a peer that still renews;
    /// - `secret_store_unusable_on_this_node`: its own secret store has been
    ///   locked or silent for `SECRET_STORE_LOST_AFTER`, and all that time
    ///   its rounds found a peer whose own answers.
    ///
    /// When the database is away for everybody, every node's lease runs out
    /// and no peer renews, so no node is unfit and the balancer keeps them
    /// all; the same holds for secret stores locked on every node. The
    /// second lease covers the seconds by which one node loses or
    /// regains the database before another. A node that hears no peer cannot
    /// tell the two apart and does not judge itself.
    pub fn unfit(&self) -> Option<&'static str> {
        if self.membership.fenced_for_good() {
            return Some("fenced");
        }
        match self.membership.state() {
            MemberState::Draining => return Some("draining"),
            MemberState::Fenced if lasted(&self.cut_off, self.membership.timing().ttl) => {
                return Some("database_unreachable_from_this_node")
            }
            MemberState::Active | MemberState::Fenced => {}
        }
        lasted(&self.store_lost, SECRET_STORE_LOST_AFTER)
            .then_some("secret_store_unusable_on_this_node")
    }

    /// The peers this node would judge dead: their lease has run out by the
    /// database clock and they have failed enough consecutive probes.
    pub fn suspects(&self) -> Vec<NodeId> {
        let mut suspects: Vec<NodeId> = self
            .lock()
            .iter()
            .filter(|(_, v)| !v.lease_live && v.consecutive_failures >= self.failures_to_suspect)
            .map(|(id, _)| *id)
            .collect();
        suspects.sort_by_key(|id| id.0);
        suspects
    }

    /// The peers whose lease has run out but which still answer: cut off
    /// from the database, alive on vRack (ADR-152 D6).
    pub fn db_partitioned(&self) -> Vec<NodeId> {
        let mut found: Vec<NodeId> = self
            .lock()
            .iter()
            .filter(|(_, v)| {
                !v.lease_live && v.consecutive_failures == 0 && v.last_answer.is_some()
            })
            .map(|(id, _)| *id)
            .collect();
        found.sort_by_key(|id| id.0);
        found
    }

    pub fn view(&self) -> HashMap<NodeId, PeerView> {
        self.lock().clone()
    }

    /// Probe every interval for the life of the process, re-reading the
    /// peers every ten rounds.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(self.interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut round = 0u32;
            loop {
                ticker.tick().await;
                if round.is_multiple_of(ROUNDS_PER_PEER_REFRESH) {
                    if let Err(e) = self.refresh_peers().await {
                        tracing::warn!(error = %e, "Could not re-read the cluster's peers");
                    }
                }
                round = round.wrapping_add(1);
                self.probe_round().await;
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<NodeId, PeerView>> {
        self.view.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// This round belongs to the run, or ends it.
fn note(run: &Run, holds: bool) {
    let mut run = run.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    *run = holds.then(|| (run.map_or(now, |(first, _)| first), now));
}

fn lasted(run: &Run, at_least: Duration) -> bool {
    run.lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some_and(|(first, last)| last - first >= at_least)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::cluster::membership::tests::{join_request, FakeLeases};
    use crate::application::cluster::membership::LeaseTiming;
    use crate::domain::cluster_membership::{LeaseRenewal, LeaseSuperseded, NodeJoin};

    /// Peers with leases as the test sets them.
    struct Leases(Mutex<Vec<NodeLease>>);

    #[async_trait::async_trait]
    impl NodeLeaseRepository for Leases {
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
            Ok(self.0.lock().unwrap().clone())
        }
    }

    /// Peers that answer unless they are down, in the state the test sets.
    struct Wire {
        down: Mutex<Vec<String>>,
        ids: HashMap<String, NodeId>,
        state: Mutex<MemberState>,
        secret_store_answers: AtomicBool,
    }

    #[async_trait::async_trait]
    impl PeerTransport for Wire {
        async fn probe(&self, address: &str, _: NodeProcess) -> anyhow::Result<ProbeAnswer> {
            if self.down.lock().unwrap().iter().any(|a| a == address) {
                anyhow::bail!("connection refused");
            }
            Ok(ProbeAnswer {
                node_id: self.ids[address],
                incarnation: NodeIncarnation(1),
                state: *self.state.lock().unwrap(),
                last_renewed_at: None,
                secret_store_answers: self.secret_store_answers.load(Ordering::SeqCst),
            })
        }
        async fn fence(&self, _: &str, t: NodeProcess, _: &str) -> anyhow::Result<FenceAnswer> {
            Ok(FenceAnswer {
                fenced: true,
                incarnation: t.incarnation,
            })
        }
    }

    fn lease(id: NodeId, address: &str, live: bool) -> NodeLease {
        NodeLease {
            node_id: id,
            incarnation: NodeIncarnation(1),
            live,
            lease_expires_at: None,
            last_renewed_at: None,
            vrack_address: None,
            grpc_address: address.to_string(),
        }
    }

    async fn setup() -> (PeerProber, Arc<Leases>, Arc<Wire>, NodeId, NodeId) {
        setup_on(Arc::new(FakeLeases::default())).await
    }

    /// This node's own leases are `mine`.
    async fn setup_on(
        mine: Arc<FakeLeases>,
    ) -> (PeerProber, Arc<Leases>, Arc<Wire>, NodeId, NodeId) {
        let me = NodeMembership::join(mine, join_request(NodeId::new()), LeaseTiming::default())
            .await
            .unwrap();
        let (b, c) = (NodeId::new(), NodeId::new());
        let leases = Arc::new(Leases(Mutex::new(vec![
            lease(me.process().node_id, "a:50056", true),
            lease(b, "b:50056", true),
            lease(c, "c:50056", true),
        ])));
        let wire = Arc::new(Wire {
            down: Mutex::new(vec![]),
            ids: HashMap::from([("b:50056".to_string(), b), ("c:50056".to_string(), c)]),
            state: Mutex::new(MemberState::Active),
            secret_store_answers: AtomicBool::new(true),
        });
        let prober = PeerProber::new(
            me,
            leases.clone(),
            wire.clone(),
            DEFAULT_PROBE_INTERVAL,
            DEFAULT_PROBE_FAILURES_TO_SUSPECT,
        );
        prober.refresh_peers().await.unwrap();
        (prober, leases, wire, b, c)
    }

    #[tokio::test]
    async fn a_node_never_probes_itself() {
        let (prober, ..) = setup().await;
        assert_eq!(prober.view().len(), 2);
    }

    /// Death needs both signals: probes failing alone, or a lease expired
    /// alone, suspects nobody.
    #[tokio::test]
    async fn a_peer_is_a_suspect_only_when_its_lease_expired_and_its_probes_fail() {
        let (prober, leases, wire, b, _) = setup().await;
        wire.down.lock().unwrap().push("b:50056".to_string());
        for _ in 0..DEFAULT_PROBE_FAILURES_TO_SUSPECT {
            prober.probe_round().await;
        }
        assert!(
            prober.suspects().is_empty(),
            "b's lease is live: a vRack partition"
        );

        leases.0.lock().unwrap()[1].live = false;
        prober.refresh_peers().await.unwrap();
        assert_eq!(prober.suspects(), vec![b]);

        wire.down.lock().unwrap().clear();
        prober.probe_round().await;
        assert!(prober.suspects().is_empty(), "one answer clears the count");
        assert_eq!(
            prober.db_partitioned(),
            vec![b],
            "alive on vRack, cut off from the database"
        );
    }

    /// Every lease expires at once (a database fail-over) while every
    /// probe answers: nobody is a suspect.
    #[tokio::test]
    async fn a_database_fail_over_suspects_nobody() {
        let (prober, leases, ..) = setup().await;
        for l in leases.0.lock().unwrap().iter_mut() {
            l.live = false;
        }
        prober.refresh_peers().await.unwrap();
        for _ in 0..10 {
            prober.probe_round().await;
        }
        assert!(prober.suspects().is_empty());
    }

    /// `seconds` seconds, one renewal attempt and one probe round in each.
    async fn live(prober: &PeerProber, seconds: u32) {
        for _ in 0..seconds {
            tokio::time::advance(Duration::from_secs(1)).await;
            prober.membership.renew_once().await;
            prober.probe_round().await;
        }
    }

    /// This node cannot reach the database and its peers can: the fault is
    /// its own, and it is over with the first renewal (ADR-152 D6, D9.2).
    #[tokio::test(start_paused = true)]
    async fn a_node_cut_off_from_the_database_alone_is_unfit_until_it_renews() {
        let mine = Arc::new(FakeLeases::default());
        let (prober, ..) = setup_on(mine.clone()).await;
        live(&prober, 5).await;
        assert_eq!(prober.unfit(), None, "a healthy node");

        mine.unreachable.store(true, Ordering::SeqCst);
        live(&prober, 13).await;
        assert_eq!(prober.unfit(), None, "its lease still lives");
        live(&prober, 27).await;
        assert_eq!(prober.unfit(), Some("database_unreachable_from_this_node"));

        mine.unreachable.store(false, Ordering::SeqCst);
        prober.membership.renew_once().await;
        assert_eq!(prober.unfit(), None, "it renewed");
    }

    /// The database is away for everybody: every node is fenced, and none is
    /// unfit, or the balancer would lose them all at once (ADR-152 D9.2).
    #[tokio::test(start_paused = true)]
    async fn a_database_away_for_every_node_makes_none_unfit() {
        let mine = Arc::new(FakeLeases::default());
        let (prober, _, wire, ..) = setup_on(mine.clone()).await;
        mine.unreachable.store(true, Ordering::SeqCst);
        // The peers' leases run out a few seconds after this one's.
        live(&prober, 19).await;
        *wire.state.lock().unwrap() = MemberState::Fenced;
        live(&prober, 300).await;
        assert_eq!(prober.membership.state(), MemberState::Fenced);
        assert_eq!(prober.unfit(), None);

        // And one peer comes back a few seconds before this node.
        *wire.state.lock().unwrap() = MemberState::Active;
        live(&prober, 5).await;
        assert_eq!(prober.unfit(), None, "a head start is no fault of its own");
    }

    /// Nobody answers: this node cannot tell its own fault from a shared one.
    #[tokio::test(start_paused = true)]
    async fn a_node_that_hears_no_peer_does_not_judge_itself() {
        let mine = Arc::new(FakeLeases::default());
        let (prober, _, wire, ..) = setup_on(mine.clone()).await;
        live(&prober, 1).await;
        wire.down
            .lock()
            .unwrap()
            .extend(["b:50056".to_string(), "c:50056".to_string()]);
        mine.unreachable.store(true, Ordering::SeqCst);
        live(&prober, 120).await;
        assert_eq!(prober.unfit(), None);
    }

    /// Probing that stalls for a while proves nothing about that while.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_prober_counts_only_the_rounds_it_made() {
        let mine = Arc::new(FakeLeases::default());
        let (prober, _, wire, ..) = setup_on(mine.clone()).await;
        mine.unreachable.store(true, Ordering::SeqCst);
        live(&prober, 17).await;
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(prober.unfit(), None, "no round was made in that minute");
        *wire.state.lock().unwrap() = MemberState::Fenced;
        live(&prober, 1).await;
        assert_eq!(prober.unfit(), None);
    }

    /// This node's own secret store is locked or silent and a peer's is not:
    /// the fault is its own, and it is over with the store's first answer
    /// (ADR-152 D9.2, aegis-architecture ITEM-362).
    #[tokio::test(start_paused = true)]
    async fn a_node_whose_secret_store_alone_is_lost_is_unfit_until_it_answers() {
        let (prober, ..) = setup().await;
        let own = Arc::new(AtomicBool::new(true));
        let prober = prober.with_secret_store(own.clone());
        live(&prober, 60).await;
        assert_eq!(prober.unfit(), None, "a healthy node");

        own.store(false, Ordering::SeqCst);
        live(&prober, 30).await;
        assert_eq!(prober.unfit(), None, "a restart takes that long");
        live(&prober, 1).await;
        assert_eq!(prober.unfit(), Some("secret_store_unusable_on_this_node"));

        own.store(true, Ordering::SeqCst);
        live(&prober, 1).await;
        assert_eq!(prober.unfit(), None, "it answers");
    }

    /// Every node's store is locked, or no peer is heard, or this node has
    /// no store at all: none of them is this node's own fault.
    #[tokio::test(start_paused = true)]
    async fn a_secret_store_lost_on_every_node_makes_none_unfit() {
        let (prober, _, wire, ..) = setup().await;
        live(&prober, 120).await;
        assert_eq!(prober.unfit(), None, "it runs without a store");

        let prober = prober.with_secret_store(Arc::new(AtomicBool::new(false)));
        wire.secret_store_answers.store(false, Ordering::SeqCst);
        live(&prober, 120).await;
        assert_eq!(prober.unfit(), None, "locked everywhere");

        wire.secret_store_answers.store(true, Ordering::SeqCst);
        live(&prober, 1).await;
        wire.down
            .lock()
            .unwrap()
            .extend(["b:50056".to_string(), "c:50056".to_string()]);
        live(&prober, 120).await;
        assert_eq!(prober.unfit(), None, "no peer is heard");
    }

    /// Fenced by a peer or replaced by a newer process: this one holds
    /// nothing until it starts again. Draining: it takes no new work.
    #[tokio::test(start_paused = true)]
    async fn a_node_fenced_for_good_or_draining_is_unfit() {
        let (prober, ..) = setup().await;
        let me = prober.membership.clone();
        me.start_drain();
        assert_eq!(prober.unfit(), Some("draining"));
        assert!(me.fence(me.incarnation(), "test"));
        assert_eq!(prober.unfit(), Some("fenced"));
    }

    #[tokio::test]
    async fn a_departed_peer_leaves_the_view() {
        let (prober, leases, _, b, c) = setup().await;
        leases.0.lock().unwrap().retain(|l| l.node_id != c);
        prober.refresh_peers().await.unwrap();
        assert_eq!(prober.view().keys().copied().collect::<Vec<_>>(), vec![b]);
    }
}
