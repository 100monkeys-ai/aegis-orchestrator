// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `EdgeRunNetwork` on a relay: where edge hosts open the streams of their
//! runs, and where the relay's own core collects them (ADR-117, Update of
//! 2026-12-23, item 4; DEC-117 clause 11; zaru ITEM-907).
//!
//! A relay dials no member of the cluster. Its core keeps some calls of
//! `Collect` open here, and the next stream a host opens is joined to one of
//! them. The relay holds no key of the orchestrator's, so it cannot tell
//! whether a ticket is real: the core does. It does look the host up, at the
//! start and for as long as the stream is open, so a revoked one is refused
//! and cut here too. It keeps nothing of a run: after a restart the core
//! collects again and the host opens its stream again, with the same ticket.
//!
//! Whoever collects is given the streams of runs, and a relay is reached from
//! outside. So `Collect` is answered to the relay's own core alone, which
//! proves itself with the envelope it seals its other calls here with.

use super::service_runs::{
    carried, hello_message, read_hello, refused, FromEdgeStream, OpenStreams, ToEdgeStream,
};
use super::service_tickets::EnrolledHosts;
use crate::domain::shared_kernel::NodeId;
use crate::infrastructure::aegis_cluster_proto::SealNodeEnvelope;
use crate::infrastructure::aegis_edge_run_proto as wire;
use crate::infrastructure::cluster::{EnvelopeError, NodeEnvelopeVerifier, NodeKeys};
use futures::future::ready;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use parking_lot::Mutex;
use prost::Message;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Notify};
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};
use wire::edge_run_network_server::EdgeRunNetwork;

/// The metadata that carries the core's envelope on `Collect`.
pub const COLLECTOR_METADATA: &str = "x-aegis-node-envelope-bin";
/// What that envelope seals: this call and no other.
pub const COLLECT: &[u8] = b"aegis.edge_run.v1.EdgeRunNetwork/Collect";

/// How long a host waits for the core to take its stream, and to accept it.
/// Both fit in the time a host gives a stream to open.
const TAKEN_WITHIN: Duration = Duration::from_secs(7);
/// The calls of `Collect` that wait here at most.
const MOST_WAITING: usize = 32;

/// A call of `Collect` that waits for a host's stream.
struct Waiting {
    join: oneshot::Sender<FromEdgeStream>,
    from_core: Streaming<wire::ToEdge>,
}

/// A host with a stream on its way to the core, until this is dropped.
struct Joining<'a> {
    hosts: &'a Mutex<HashSet<NodeId>>,
    host: NodeId,
}

impl Drop for Joining<'_> {
    fn drop(&mut self) {
        self.hosts.lock().remove(&self.host);
    }
}

/// The service on a relay.
pub struct EdgeRunRelay {
    hosts: EnrolledHosts,
    envelopes: Arc<NodeEnvelopeVerifier>,
    nodes: Arc<dyn NodeKeys>,
    /// The member this relay belongs to.
    core: Option<NodeId>,
    look_every: Duration,
    waiting: Mutex<Vec<Waiting>>,
    more: Notify,
    /// The hosts with a stream on its way to the core.
    joining: Mutex<HashSet<NodeId>>,
    /// The streams the core has accepted.
    accepted: OpenStreams,
}

impl EdgeRunRelay {
    /// The relay of `core`, whose key is one of `nodes`. Hosts are looked up
    /// every `look_every`: [`LOOK_EVERY`](super::service_runs::LOOK_EVERY).
    pub fn new(
        hosts: EnrolledHosts,
        envelopes: Arc<NodeEnvelopeVerifier>,
        nodes: Arc<dyn NodeKeys>,
        core: Option<NodeId>,
        look_every: Duration,
    ) -> Self {
        Self {
            hosts,
            envelopes,
            nodes,
            core,
            look_every,
            waiting: Mutex::default(),
            more: Notify::new(),
            joining: Mutex::default(),
            accepted: OpenStreams::default(),
        }
    }

    /// Let a stream of `host` on its way to the core. The calls of `Collect`
    /// that wait here are few, so one host has one of them at a time. A host
    /// that is refused tries again.
    fn begin_joining(&self, host: NodeId) -> Result<Joining<'_>, Status> {
        if !self.joining.lock().insert(host) {
            return Err(Status::resource_exhausted(
                "another stream of this host is being taken",
            ));
        }
        let hosts = &self.joining;
        Ok(Joining { hosts, host })
    }

    /// Whether the caller is this relay's own core.
    async fn admit_core(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let core = self.core;
        let core = core.ok_or_else(|| Status::failed_precondition("this relay has no core"))?;
        let envelope = metadata
            .get_bin(COLLECTOR_METADATA)
            .and_then(|envelope| envelope.to_bytes().ok())
            .and_then(|envelope| SealNodeEnvelope::decode(envelope).ok())
            .ok_or(EnvelopeError::Missing)?;
        let caller = self.envelopes.open(&envelope, self.nodes.as_ref()).await?;
        if caller.node_id != core || envelope.payload != COLLECT {
            return Err(Status::permission_denied(
                "this relay is another member's to collect from",
            ));
        }
        Ok(())
    }

    /// Give `stream` to a call of `Collect`, once there is one, and answer
    /// what the core sends on it.
    async fn join(&self, mut stream: FromEdgeStream) -> Streaming<wire::ToEdge> {
        loop {
            let Waiting { join, from_core } = self.next_waiting().await;
            match join.send(stream) {
                Ok(()) => return from_core,
                // The core has gone from this one.
                Err(back) => stream = back,
            }
        }
    }

    async fn next_waiting(&self) -> Waiting {
        loop {
            let more = self.more.notified();
            tokio::pin!(more);
            // Told of what comes from here on, also between the look and the
            // wait.
            more.as_mut().enable();
            // The newest: a core that went without a word left older ones.
            let newest = self.waiting.lock().pop();
            if let Some(newest) = newest {
                return newest;
            }
            more.await;
        }
    }
}

#[tonic::async_trait]
impl EdgeRunNetwork for EdgeRunRelay {
    type CarryStream = ToEdgeStream;
    type CollectStream = FromEdgeStream;

    async fn carry(
        &self,
        request: Request<Streaming<wire::FromEdge>>,
    ) -> Result<Response<Self::CarryStream>, Status> {
        let mut inbound = request.into_inner().boxed();
        let hello = read_hello(&mut inbound).await?;
        let ticket = self.hosts.signed(&hello.ticket, &hello.signature).await;
        let ticket = ticket.map_err(refused)?;
        let host = ticket.edge.node_id;
        let _joining = self.begin_joining(host)?;

        let revoked = self.hosts.watch(&ticket.edge, self.look_every);
        // The looking ends with this call, unless the call is answered.
        let ends = revoked.clone().drop_guard();
        let inbound = stream::iter([Ok(hello_message(hello))])
            .chain(inbound)
            .take_until(revoked.clone().cancelled_owned());
        let untaken = || Status::unavailable("no member of the cluster took this stream");
        let joined = tokio::time::timeout(TAKEN_WITHIN, self.join(inbound.boxed())).await;
        let mut from_core = joined.map_err(|_| untaken())?;
        // The core says no by ending the call without a word.
        let first = tokio::time::timeout(TAKEN_WITHIN, from_core.message()).await;
        let first = first.map_err(|_| untaken())??.ok_or_else(untaken)?;
        ends.disarm();
        // The core knows the ticket is real, so the run is this host's.
        self.accepted.opened(host, ticket.run, &revoked);
        let messages = stream::iter([Ok(first)]).chain(from_core).boxed();
        Ok(Response::new(carried(messages, revoked)))
    }

    async fn collect(
        &self,
        request: Request<Streaming<wire::ToEdge>>,
    ) -> Result<Response<Self::CollectStream>, Status> {
        self.admit_core(request.metadata()).await?;
        let (join, joined) = later();
        {
            let mut waiting = self.waiting.lock();
            waiting.retain(|waiting| !waiting.join.is_closed());
            if waiting.len() >= MOST_WAITING {
                return Err(Status::resource_exhausted("enough calls wait here"));
            }
            let from_core = request.into_inner();
            waiting.push(Waiting { join, from_core });
        }
        self.more.notify_waiters();
        Ok(Response::new(joined))
    }
}

/// A stream that is given later. It is empty if what gives it is dropped.
pub(super) fn later<T: Send + 'static>() -> (
    oneshot::Sender<BoxStream<'static, T>>,
    BoxStream<'static, T>,
) {
    let (give, given) = oneshot::channel::<BoxStream<'static, T>>();
    let given = stream::once(given).filter_map(|given| ready(given.ok()));
    (give, given.flatten().boxed())
}
