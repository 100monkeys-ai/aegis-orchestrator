// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `EdgeRunNetwork` on a member of the cluster: the streams edge hosts open
//! for its runs (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11;
//! zaru ITEM-907).
//!
//! A host may reach another member than the one that holds its run. The
//! ticket names the holder, and the stream is passed on to it, once. Each
//! member a stream goes through reads the ticket and looks the host up for
//! itself, at the start and for as long as the stream is open.
//!
//! A run has one stream. Whatever holds or passes on an older one lets go of
//! it, and of one that is cut, also when the host reads nothing of it.

use super::edge_runs::{Attached, EdgeRuns, FromEdge};
use super::runs_wire::Outbound;
use super::service_tickets::{RunTickets, Ticket};
use crate::domain::shared_kernel::NodeId;
use crate::infrastructure::aegis_edge_run_proto as wire;
use futures::future::{ready, BoxFuture};
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::{Request, Response, Status, Streaming};
use tracing::{info, warn};
use uuid::Uuid;
use wire::edge_run_network_client::EdgeRunNetworkClient;
use wire::edge_run_network_server::EdgeRunNetwork;

/// How long each side has to answer the other when a stream is opened.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);
/// How often the host of an open stream is looked up: one that was revoked
/// meanwhile loses it, also when it is enrolled anew by then.
pub const LOOK_EVERY: Duration = Duration::from_secs(15);
/// The messages of a run that wait for its stream.
const MESSAGES: usize = 64;
/// The messages that were taken from a stream and wait for its host. Few: a
/// host that reads nothing keeps them here for as long as its connection is.
const TAKEN: usize = 2;
/// Marks a stream another member passed on, so that none goes round.
const PASSED_ON: &str = "x-aegis-edge-run-passed-on";

/// What an edge host sends, first its hello.
pub type FromEdgeStream = BoxStream<'static, Result<wire::FromEdge, Status>>;
/// What an edge host is sent.
pub type ToEdgeStream = BoxStream<'static, Result<wire::ToEdge, Status>>;

/// The way to the other members of the cluster.
#[tonic::async_trait]
pub trait RunMembers: Send + Sync {
    /// A connection to `member`, for one run's stream alone: on a shared one
    /// a run that takes nothing more would hold up the others.
    async fn connect(&self, member: Uuid) -> Result<Channel, String>;
}

/// The service on this member, `me`.
pub struct EdgeRunService {
    tickets: Arc<RunTickets>,
    runs: Arc<EdgeRuns>,
    me: Uuid,
    members: Arc<dyn RunMembers>,
    look_every: Duration,
    /// The streams this member passes on.
    passed: OpenStreams,
}

impl EdgeRunService {
    /// Hosts are looked up every `look_every`: [`LOOK_EVERY`].
    pub fn new(
        tickets: Arc<RunTickets>,
        runs: Arc<EdgeRuns>,
        me: Uuid,
        members: Arc<dyn RunMembers>,
        look_every: Duration,
    ) -> Self {
        Self {
            tickets,
            runs,
            me,
            members,
            look_every,
            passed: OpenStreams::default(),
        }
    }

    /// The runs on edge hosts that this member holds.
    pub fn runs(&self) -> &Arc<EdgeRuns> {
        &self.runs
    }

    /// Take the stream a host opened, and answer what it is sent. One
    /// `passed_on` by another member goes no further.
    pub async fn take(
        &self,
        mut inbound: FromEdgeStream,
        passed_on: bool,
    ) -> Result<ToEdgeStream, Status> {
        let hello = read_hello(&mut inbound).await?;
        let ticket = self.tickets.read(&hello.ticket, &hello.signature).await;
        let ticket = ticket.map_err(refused)?;
        if ticket.member == self.me {
            return self.serve(ticket, inbound);
        }
        if passed_on {
            return Err(Status::unavailable("another member holds this run"));
        }
        self.pass_on(ticket, hello, inbound).await
    }

    fn serve(&self, ticket: Ticket, inbound: FromEdgeStream) -> Result<ToEdgeStream, Status> {
        let (out, messages) = mpsc::channel(MESSAGES);
        let attached = self
            .runs
            .attach(ticket.run, &ticket.edge, out)
            .map_err(Status::not_found)?;
        let revoked = self.tickets.hosts().watch(&ticket.edge, self.look_every);
        let cut = revoked.clone();
        tokio::spawn(async move {
            let why = read_on(&attached, inbound, &revoked).await;
            revoked.cancel();
            info!(run = %ticket.run, edge = %ticket.edge.node_id, %why, "an edge run's stream ended");
        });
        let accepted = wire::ToEdge {
            message: Some(wire::to_edge::Message::Accepted(wire::Accepted {})),
        };
        let messages = ReceiverStream::new(messages).map(wire::ToEdge::from);
        let messages = stream::iter([accepted]).chain(messages).map(Ok);
        Ok(carried(messages.boxed(), cut))
    }

    /// Carry the stream to the member that holds the run, and what it answers
    /// back, until either side ends it, the host is revoked, or a newer stream
    /// of the run is passed on.
    fn pass_on(
        &self,
        ticket: Ticket,
        hello: wire::Hello,
        inbound: FromEdgeStream,
    ) -> BoxFuture<'_, Result<ToEdgeStream, Status>> {
        Box::pin(async move {
            let channel = self.members.connect(ticket.member).await.map_err(|why| {
                warn!(member = %ticket.member, %why, "an edge run's stream could not be passed on");
                Status::unavailable("the member that holds this run does not answer")
            })?;
            let revoked = self.tickets.hosts().watch(&ticket.edge, self.look_every);
            let inbound = stream::iter([hello_message(hello)])
                .chain(inbound.scan((), |_, message| ready(message.ok())))
                .take_until(revoked.clone().cancelled_owned())
                .boxed();
            let answered = {
                // The looking ends with this call, unless the call is answered.
                let ends = revoked.clone().drop_guard();
                let mut request = Request::new(Outbound(inbound));
                let mark = MetadataValue::from_static("1");
                request.metadata_mut().insert(PASSED_ON, mark);
                let mut client = EdgeRunNetworkClient::new(channel);
                let answer = tokio::time::timeout(ANSWERS_WITHIN, client.carry(request)).await;
                let answer = answer.map_err(|_| Status::deadline_exceeded("no answer came"))??;
                ends.disarm();
                answer.into_inner()
            };
            let Ticket { edge, run, member } = ticket;
            info!(%run, edge = %edge.node_id, %member, "an edge run's stream is passed on");
            self.passed.opened(edge.node_id, run, &revoked);
            Ok(carried(answered.boxed(), revoked))
        })
    }
}

#[tonic::async_trait]
impl EdgeRunNetwork for EdgeRunService {
    type CarryStream = ToEdgeStream;
    type CollectStream = FromEdgeStream;

    async fn carry(
        &self,
        request: Request<Streaming<wire::FromEdge>>,
    ) -> Result<Response<Self::CarryStream>, Status> {
        let passed_on = request.metadata().contains_key(PASSED_ON);
        let outbound = self.take(request.into_inner().boxed(), passed_on).await?;
        Ok(Response::new(outbound))
    }

    /// A member dials the others itself; only a relay is collected from.
    async fn collect(
        &self,
        _: Request<Streaming<wire::ToEdge>>,
    ) -> Result<Response<Self::CollectStream>, Status> {
        Err(Status::unimplemented("this node relays no edge run"))
    }
}

/// The hello a host's stream begins with.
pub(super) async fn read_hello(inbound: &mut FromEdgeStream) -> Result<wire::Hello, Status> {
    let first = tokio::time::timeout(ANSWERS_WITHIN, inbound.next())
        .await
        .map_err(|_| Status::deadline_exceeded("no hello came"))?
        .transpose()?;
    match first.and_then(|first| first.message) {
        Some(wire::from_edge::Message::Hello(hello)) => Ok(hello),
        _ => Err(Status::invalid_argument("the first message is a hello")),
    }
}

pub(super) fn hello_message(hello: wire::Hello) -> wire::FromEdge {
    wire::FromEdge {
        message: Some(wire::from_edge::Message::Hello(hello)),
    }
}

/// The host is told no more than that it was refused.
pub(super) fn refused(why: String) -> Status {
    warn!(%why, "an edge run's stream was refused");
    Status::permission_denied("the ticket is not accepted")
}

/// The streams that are open through this node, the newest of each run of a
/// host, by what cuts it.
#[derive(Default)]
pub(super) struct OpenStreams(Arc<Mutex<HashMap<(NodeId, Uuid), CancellationToken>>>);

impl OpenStreams {
    /// The stream that `cut` cuts is the one of `host`'s `run` from now on.
    /// The one before it is cut. Called once the run's holder accepted it.
    pub(super) fn opened(&self, host: NodeId, run: Uuid, cut: &CancellationToken) {
        let of = (host, run);
        let earlier = self.0.lock().insert(of, cut.clone());
        if let Some(earlier) = earlier {
            earlier.cancel();
        }
        let (streams, cut) = (self.0.clone(), cut.clone());
        tokio::spawn(async move {
            cut.cancelled().await;
            let mut streams = streams.lock();
            // A newer one stays.
            if streams.get(&of).is_some_and(|now| now.is_cancelled()) {
                streams.remove(&of);
            }
        });
    }
}

/// `messages` for a host, until `cut` is cancelled. A task of its own takes
/// them, so that `messages` is let go of at the cut although the host reads
/// nothing and nobody asks for the next one. `cut` is cancelled when they end,
/// and when the host's end is gone.
pub(super) fn carried<T: Send + 'static>(
    messages: BoxStream<'static, Result<T, Status>>,
    cut: CancellationToken,
) -> BoxStream<'static, Result<T, Status>> {
    let (out, taken) = mpsc::channel(TAKEN);
    tokio::spawn(async move {
        let _ends = cut.clone().drop_guard();
        tokio::select! {
            biased;
            _ = cut.cancelled() => {}
            _ = out.closed() => {}
            _ = carry_on(messages, &out) => {}
        }
    });
    ReceiverStream::new(taken).boxed()
}

/// Give `messages` to `out`, up to the first error.
async fn carry_on<T>(
    mut messages: BoxStream<'static, Result<T, Status>>,
    out: &mpsc::Sender<Result<T, Status>>,
) {
    while let Some(message) = messages.next().await {
        let last = message.is_err();
        if out.send(message).await.is_err() || last {
            return;
        }
    }
}

/// Take what the host sends until the stream is to end, and answer why.
async fn read_on(
    attached: &Attached,
    mut inbound: FromEdgeStream,
    revoked: &CancellationToken,
) -> String {
    loop {
        let message = tokio::select! {
            _ = attached.over() => return "the run is over, or has a newer stream".to_string(),
            _ = revoked.cancelled() => return "the edge host was revoked, or is gone".to_string(),
            message = inbound.next() => message,
        };
        let taken = match message {
            Some(Ok(message)) => FromEdge::try_from(message)
                .and_then(|message| attached.receive(message).map_err(|e| e.to_string())),
            Some(Err(status)) => Err(status.to_string()),
            None => Err("the host closed it".to_string()),
        };
        if let Err(why) = taken {
            return why;
        }
    }
}
