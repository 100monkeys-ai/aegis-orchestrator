// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The ways of a run's stream from a member of the cluster: to its own relay,
//! where it collects the streams edge hosts open, and to the other members
//! (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11; zaru ITEM-907).

use super::runs_wire::Outbound;
use super::service_runs::{EdgeRunService, RunMembers, ToEdgeStream};
use super::service_transit::{later, COLLECT, COLLECTOR_METADATA};
use crate::domain::cluster::NodeClusterRepository;
use crate::domain::shared_kernel::NodeId;
use crate::infrastructure::aegis_edge_run_proto as wire;
use crate::infrastructure::cluster::cluster_tls::{self, ClusterTls};
use crate::infrastructure::cluster::GrpcPeerTransport;
use anyhow::Context;
use futures::future::ready;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tonic::metadata::BinaryMetadataValue;
use tonic::transport::Channel;
use tonic::{Request, Streaming};
use tracing::{info, warn};
use uuid::Uuid;
use wire::edge_run_network_client::EdgeRunNetworkClient;

/// The calls of `Collect` that wait at the relay. A host whose stream finds
/// none waits for the next.
const WAITING: usize = 4;
/// The pause before a call is made again, doubled after each failure. The
/// longest is far less than a run's reconnect time: a relay that restarts
/// loses no run.
const FIRST_PAUSE: Duration = Duration::from_millis(250);
const LONGEST_PAUSE: Duration = Duration::from_secs(4);
/// How long a connection, and the answer to a call, may take.
const ANSWERS_WITHIN: Duration = Duration::from_secs(5);
/// A connection that says nothing is asked after this long whether its other
/// end is there, which has as long to say so.
const ASKED_AFTER: Duration = Duration::from_secs(10);

/// A connection of its own to `address`, for one stream.
async fn connect(address: &str, tls: Option<&ClusterTls>) -> anyhow::Result<Channel> {
    cluster_tls::endpoint(address, tls)?
        .connect_timeout(ANSWERS_WITHIN)
        .http2_keep_alive_interval(ASKED_AFTER)
        .keep_alive_timeout(ASKED_AFTER)
        .keep_alive_while_idle(true)
        .connect()
        .await
        .with_context(|| format!("connect to {address}"))
}

/// The members of the cluster, at the addresses they registered.
pub struct ClusterMembers {
    pub nodes: Arc<dyn NodeClusterRepository>,
    pub tls: Option<ClusterTls>,
}

#[async_trait::async_trait]
impl RunMembers for ClusterMembers {
    async fn connect(&self, member: Uuid) -> Result<Channel, String> {
        let node = self.nodes.find_peer(&NodeId(member)).await;
        let node = node.map_err(|e| format!("its record could not be read: {e}"))?;
        let node = node.ok_or("it is not in the cluster")?;
        let channel = connect(&node.grpc_address, self.tls.as_ref()).await;
        channel.map_err(|e| format!("{e:#}"))
    }
}

/// Collects the streams of runs from this member's own relay.
pub struct RelayCollector {
    relay: String,
    identity: Arc<GrpcPeerTransport>,
    service: Arc<EdgeRunService>,
}

type Collected = (
    oneshot::Sender<BoxStream<'static, wire::ToEdge>>,
    Streaming<wire::FromEdge>,
);

impl RelayCollector {
    /// Collect at `relay`, as the member `identity` seals its calls as, for
    /// `service`.
    pub fn new(
        relay: String,
        identity: Arc<GrpcPeerTransport>,
        service: Arc<EdgeRunService>,
    ) -> Self {
        Self {
            relay,
            identity,
            service,
        }
    }

    /// Collect for as long as this is polled.
    pub async fn run(&self) {
        futures::future::join_all((0..WAITING).map(|_| self.keep_one_waiting())).await;
    }

    async fn keep_one_waiting(&self) {
        let (mut pause, mut said) = (FIRST_PAUSE, false);
        loop {
            match self.call().await {
                Ok((answer, mut from_relay)) => {
                    (pause, said) = (FIRST_PAUSE, false);
                    // Nothing comes until a host's stream is joined to it.
                    if let Ok(Some(hello)) = from_relay.message().await {
                        let inbound = stream::iter([Ok(hello)]).chain(from_relay).boxed();
                        let service = self.service.clone();
                        tokio::spawn(async move {
                            match service.take(inbound, false).await {
                                Ok(outbound) => {
                                    let _ = answer.send(plain(outbound));
                                }
                                // The relay is told by the call's end.
                                Err(why) => info!(%why, "a collected stream was not taken"),
                            }
                        });
                        continue;
                    }
                }
                Err(e) if !said => {
                    let why = format!("{e:#}");
                    warn!(%why, "no edge run's stream can be collected from the relay; trying on");
                    said = true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// One call of `Collect`, answered by the relay and with no host's stream
    /// on it yet.
    async fn call(&self) -> anyhow::Result<Collected> {
        // No TLS of the cluster's: a relay has none of its certificates.
        let channel = connect(&self.relay, None).await?;
        let envelope = self.identity.envelope(COLLECT.to_vec()).await?;
        let envelope = BinaryMetadataValue::from_bytes(&envelope.encode_to_vec());
        let (answer, outbound) = later();
        let mut request = Request::new(Outbound(outbound));
        request
            .metadata_mut()
            .insert_bin(COLLECTOR_METADATA, envelope);
        let mut client = EdgeRunNetworkClient::new(channel);
        let collected = tokio::time::timeout(ANSWERS_WITHIN, client.collect(request)).await;
        let collected = collected.context("the relay does not answer")??;
        Ok((answer, collected.into_inner()))
    }
}

/// `messages` up to the first error, which ends them.
fn plain(messages: ToEdgeStream) -> BoxStream<'static, wire::ToEdge> {
    messages.scan((), |_, message| ready(message.ok())).boxed()
}
