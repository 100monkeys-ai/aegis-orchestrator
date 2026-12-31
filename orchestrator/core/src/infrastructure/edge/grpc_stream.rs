// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 ConnectEdge / RotateEdgeKey tonic handler glue.
//!
//! See `crate::application::edge::connect_edge` and
//! `crate::application::edge::rotate_edge_key` for the underlying logic.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

use crate::application::cluster::refusal::told;
use crate::application::edge::connect_edge::ConnectEdgeService;
use crate::application::edge::rotate_edge_key::RotateEdgeKeyService;
use crate::infrastructure::aegis_cluster_proto::{
    EdgeCommand, EdgeEvent, RotateEdgeKeyRequest, RotateEdgeKeyResponse,
};

pub type EdgeCommandStream = Pin<Box<dyn Stream<Item = Result<EdgeCommand, Status>> + Send>>;

pub async fn handle_connect_edge(
    service: Arc<ConnectEdgeService>,
    request: Request<Streaming<EdgeEvent>>,
) -> Result<Response<EdgeCommandStream>, Status> {
    let mut inbound = request.into_inner();
    let (cmd_tx, cmd_rx) = mpsc::channel::<EdgeCommand>(32);

    let svc = service.clone();
    tokio::spawn(async move {
        if let Some(event) = first_event(&mut inbound).await {
            if let Err(e) = svc.handle_stream(event, inbound, cmd_tx).await {
                tracing::warn!(error = %e, "ConnectEdge stream terminated with error");
            }
        }
    });

    let outbound: EdgeCommandStream = Box::pin(ReceiverStream::new(cmd_rx).map(Ok));
    Ok(Response::new(outbound))
}

/// How long an opened stream may wait with its first message. A daemon sends
/// its Hello together with the call.
const FIRST_MESSAGE_WAIT: Duration = Duration::from_secs(30);

/// The first message of a stream, or `None` when the stream ended, failed or
/// stayed silent for [`FIRST_MESSAGE_WAIT`] before it.
async fn first_event<S>(inbound: &mut S) -> Option<EdgeEvent>
where
    S: Stream<Item = Result<EdgeEvent, Status>> + Unpin,
{
    let Ok(first) = tokio::time::timeout(FIRST_MESSAGE_WAIT, inbound.next()).await else {
        tracing::debug!("ConnectEdge stream sent no first message in time; closing it");
        return None;
    };
    match first? {
        Ok(event) => Some(event),
        Err(e) => {
            tracing::warn!(error = %e, "ConnectEdge first message error");
            None
        }
    }
}

pub async fn handle_rotate_edge_key(
    service: Arc<RotateEdgeKeyService>,
    request: Request<RotateEdgeKeyRequest>,
) -> Result<Response<RotateEdgeKeyResponse>, Status> {
    let req = request.into_inner();
    let resp = service
        .rotate(req)
        .await
        .map_err(|e| Status::internal(told("rotating an edge's key", &e)))?;
    Ok(Response::new(resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_stream_without_a_first_message_is_let_go() {
        let mut inbound = tokio_stream::pending::<Result<EdgeEvent, Status>>();
        let limit = Duration::from_secs(31);
        let waited = tokio::time::timeout(limit, first_event(&mut inbound)).await;
        assert!(
            matches!(waited, Ok(None)),
            "the wait must end by itself within 30 seconds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_message_within_the_time_is_taken() {
        let (tx, rx) = mpsc::channel::<Result<EdgeEvent, Status>>(1);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(29)).await;
            let _ = tx.send(Ok(EdgeEvent { event: None })).await;
        });
        let mut inbound = ReceiverStream::new(rx);
        assert!(first_event(&mut inbound).await.is_some());
    }
}
