// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An isolated run's orders on their way to its edge host, each a sealed
//! command like any other the host is sent, whichever member of the cluster
//! holds the host's stream (ADR-117, Update of 2026-12-23, item 7; ADR-152
//! D8; zaru ITEM-907).

use super::edge_runs::EdgeHostOrders;
use super::runs_orders::{order_args, EdgeRunOrder, EDGE_RUN_TOOL};
use super::service_tickets::{RunTickets, Ticket};
use crate::application::edge::dispatch_to_edge::{DispatchRequest, DispatchToEdgeService};
use crate::application::edge::json_value_to_prost_struct;
use crate::application::host_state_service::{principal_envelope, HostStatePrincipal};
use crate::domain::edge::{EdgeDaemonRepository, Enrolment};
use crate::domain::edge_run::{ContainerOrder, RunFiles, RunOrder, ServiceNetworkOrder};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// How long a host has to make a run's networks and start its sidecar.
const OPENS_WITHIN: Duration = Duration::from_secs(60);
/// How long a host has to put a part of a run's files into their volume. A
/// part is some megabytes over a person's own connection, and the first one
/// waits for the volume to be made.
const FILES_WITHIN: Duration = Duration::from_secs(120);
/// How long a host has to say that it took any other order.
const TAKES_WITHIN: Duration = Duration::from_secs(20);

/// The name an order's command carries where a tool's names its security
/// context. No host reads it: an order is admitted by its own signature.
const NO_CONTEXT: &str = "edge-run";

/// Signs each order and sends it to its host.
pub struct SealedEdgeOrders {
    dispatch: Arc<DispatchToEdgeService>,
    edges: Arc<dyn EdgeDaemonRepository>,
    issuer: Arc<SecurityTokenIssuer>,
    tickets: Arc<RunTickets>,
    /// This member, which holds the runs it orders.
    me: Uuid,
}

impl SealedEdgeOrders {
    pub fn new(
        dispatch: Arc<DispatchToEdgeService>,
        edges: Arc<dyn EdgeDaemonRepository>,
        issuer: Arc<SecurityTokenIssuer>,
        tickets: Arc<RunTickets>,
        me: Uuid,
    ) -> Self {
        Self {
            dispatch,
            edges,
            issuer,
            tickets,
            me,
        }
    }

    /// Send `order` to the host as it was enrolled when its run was placed on
    /// it. One that is enrolled otherwise by now is sent nothing.
    async fn send(
        &self,
        edge: &Enrolment,
        about: Uuid,
        order: EdgeRunOrder,
        within: Duration,
    ) -> Result<(), String> {
        let node_id = edge.node_id;
        let host = self.edges.get(&node_id).await;
        let host = host.map_err(|e| format!("its record could not be read: {e}"))?;
        let host = host.ok_or("it is not enrolled")?;
        if host.enrolment() != *edge {
            return Err("it was enrolled anew since the run was placed on it".to_string());
        }
        let args = order_args(&self.issuer, &node_id.to_string(), order)
            .await
            .map_err(|e| format!("the order could not be signed: {e}"))?;
        // The tenant of the enrolment: whether the run may use the host was
        // decided when it was placed.
        let principal = HostStatePrincipal::Attested {
            principal: format!("tenant:{}", edge.tenant_id.as_str()),
            via: "edge_run",
            reference: about.to_string(),
        };
        let request = DispatchRequest {
            node_id,
            user_seal_envelope: principal_envelope(
                &principal,
                &edge.tenant_id,
                NO_CONTEXT.to_string(),
            ),
            tenant_id: edge.tenant_id.clone(),
            tool_name: EDGE_RUN_TOOL.to_string(),
            args: json_value_to_prost_struct(args)?,
            security_context_name: NO_CONTEXT.to_string(),
            deadline: within,
            stop_if_abandoned: false,
        };
        let answer = self.dispatch.dispatch_to(edge, request).await;
        let answer = answer.map_err(|e| e.to_string())?;
        match (answer.ok, answer.error_message) {
            (true, _) => Ok(()),
            (false, why) if !why.is_empty() => Err(why),
            (false, _) => Err(format!("it refused the order ({})", answer.error_kind)),
        }
    }
}

#[async_trait]
impl EdgeHostOrders for SealedEdgeOrders {
    async fn open(&self, edge: &Enrolment, order: &RunOrder) -> Result<(), String> {
        let ticket = Ticket {
            edge: edge.clone(),
            run: order.run,
            member: self.me,
        };
        let ticket = self.tickets.issue(ticket).await;
        let ticket = ticket.map_err(|e| e.to_string())?;
        let order = order.clone();
        let run = order.run;
        let order = EdgeRunOrder::Open { order, ticket };
        self.send(edge, run, order, OPENS_WITHIN).await
    }

    async fn files(&self, edge: &Enrolment, part: &RunFiles) -> Result<(), String> {
        let run = part.run;
        let part = part.clone();
        self.send(edge, run, EdgeRunOrder::Files { part }, FILES_WITHIN)
            .await
    }

    async fn run(&self, edge: &Enrolment, order: &ContainerOrder) -> Result<(), String> {
        let run = order.run;
        let order = Box::new(order.clone());
        self.send(edge, run, EdgeRunOrder::Run { order }, TAKES_WITHIN)
            .await
    }

    async fn stop(&self, edge: &Enrolment, step: Uuid) -> Result<(), String> {
        self.send(edge, step, EdgeRunOrder::Stop { step }, TAKES_WITHIN)
            .await
    }

    async fn close(&self, edge: &Enrolment, run: Uuid) -> Result<(), String> {
        self.send(edge, run, EdgeRunOrder::Close { run }, TAKES_WITHIN)
            .await
    }

    async fn join(&self, edge: &Enrolment, order: &ServiceNetworkOrder) -> Result<(), String> {
        let run = order.run;
        let order = order.clone();
        self.send(edge, run, EdgeRunOrder::Join { order }, TAKES_WITHIN)
            .await
    }

    async fn leave(&self, edge: &Enrolment, run: Uuid, service: u32) -> Result<(), String> {
        let order = EdgeRunOrder::Leave { run, service };
        self.send(edge, run, order, TAKES_WITHIN).await
    }
}
