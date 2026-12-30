// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a member of the cluster offers the edge hosts of its runs, put
//! together: the service their streams reach, here and through this member's
//! own relay (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11; zaru
//! ITEM-907).

use std::sync::Arc;

use aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService;
use aegis_orchestrator_core::domain::edge::EdgeDaemonRepository;
use aegis_orchestrator_core::domain::edge_secrets::EdgeSecretLog;
use aegis_orchestrator_core::domain::shared_kernel::NodeId;
use aegis_orchestrator_core::infrastructure::aegis_edge_run_proto::edge_run_network_server::EdgeRunNetworkServer;
use aegis_orchestrator_core::infrastructure::cluster::GrpcPeerTransport;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{EdgeRuns, RECONNECT_WITHIN};
use aegis_orchestrator_core::infrastructure::edge::service_orders::SealedEdgeOrders;
use aegis_orchestrator_core::infrastructure::edge::service_runs::{EdgeRunService, LOOK_EVERY};
use aegis_orchestrator_core::infrastructure::edge::service_tickets::RunTickets;
use aegis_orchestrator_core::infrastructure::edge::service_uplink::{
    ClusterMembers, RelayCollector,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use tonic::transport::server::Router;

/// The runs on edge hosts that the member `me` holds, and the service that
/// takes their streams. Which secrets a host is sent for a run is recorded in
/// `secret_log` first.
pub(crate) fn edge_run_service(
    me: NodeId,
    dispatch: Arc<DispatchToEdgeService>,
    edges: Arc<dyn EdgeDaemonRepository>,
    issuer: Arc<SecurityTokenIssuer>,
    events: Arc<EventBus>,
    members: ClusterMembers,
    secret_log: Arc<dyn EdgeSecretLog>,
) -> Arc<EdgeRunService> {
    let tickets = Arc::new(RunTickets::new(issuer.clone(), edges.clone()));
    let orders = SealedEdgeOrders::new(dispatch, edges, issuer, tickets.clone(), me.0);
    let runs = EdgeRuns::new(Arc::new(orders), events, RECONNECT_WITHIN).recording(secret_log);
    Arc::new(EdgeRunService::new(
        tickets,
        Arc::new(runs),
        me.0,
        Arc::new(members),
        LOOK_EVERY,
    ))
}

/// Offer `service` on this member's `cluster_server`. The streams that edge
/// hosts open at its own relay are collected for the same service, for the
/// life of the process. `own_relay` is the relay's address, with the identity
/// this member calls it as. Without a service nothing is offered or collected.
pub(crate) fn offer(
    cluster_server: Router,
    service: Option<Arc<EdgeRunService>>,
    own_relay: Option<(Arc<GrpcPeerTransport>, String)>,
) -> Router {
    let Some(service) = service else {
        return cluster_server;
    };
    if let Some((identity, relay)) = own_relay {
        let collector = RelayCollector::new(relay, identity, service.clone());
        tokio::spawn(async move { collector.run().await });
    }
    cluster_server.add_service(EdgeRunNetworkServer::from_arc(service))
}
