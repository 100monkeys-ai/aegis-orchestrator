// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The network layer's events (AEGIS ADR-169 D11)
//!
//! Every connection decision is an event: allowed, denied, and closed with
//! its byte counts, plus the names the run's DNS refused. Each carries the
//! tenant, execution, state, container role and workload identity of the
//! container that made it.

use crate::domain::network_decision::DenyReason;
use crate::domain::network_policy::{Protocol, TlsMode};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Whose connection an event records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkEventContext {
    pub tenant_id: String,
    /// The run: the workflow execution, or the agent execution.
    pub execution_id: uuid::Uuid,
    /// The workflow state, where the container is one state's.
    pub state_name: Option<String>,
    /// `step`, `service`, `agent`, `git` or `tool`.
    pub container_role: String,
    /// The run's SEAL workload identity, where it has one.
    pub workload_identity: Option<String>,
}

/// One network layer event (ADR-169 D11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum NetworkEvent {
    NetworkConnectionAllowed {
        context: NetworkEventContext,
        connection_id: uuid::Uuid,
        rule: String,
        host: String,
        port: u16,
        protocol: Option<Protocol>,
        resolved_address: IpAddr,
        tls: TlsMode,
        at: DateTime<Utc>,
    },
    NetworkConnectionDenied {
        context: NetworkEventContext,
        host: Option<String>,
        port: u16,
        protocol: Option<Protocol>,
        reason: DenyReason,
        at: DateTime<Utc>,
    },
    NetworkConnectionClosed {
        context: NetworkEventContext,
        connection_id: uuid::Uuid,
        host: String,
        port: u16,
        bytes_in: u64,
        bytes_out: u64,
        duration_ms: u64,
        close_reason: String,
        at: DateTime<Utc>,
    },
    NetworkDnsDenied {
        context: NetworkEventContext,
        name: String,
        query_type: u16,
        /// How many times the run asked for the name so far.
        count: u64,
        at: DateTime<Utc>,
    },
}

impl NetworkEvent {
    pub fn context(&self) -> &NetworkEventContext {
        match self {
            NetworkEvent::NetworkConnectionAllowed { context, .. }
            | NetworkEvent::NetworkConnectionDenied { context, .. }
            | NetworkEvent::NetworkConnectionClosed { context, .. }
            | NetworkEvent::NetworkDnsDenied { context, .. } => context,
        }
    }

    /// The event's kind, as stored in `network_events`.
    pub fn kind(&self) -> &'static str {
        match self {
            NetworkEvent::NetworkConnectionAllowed { .. } => "NetworkConnectionAllowed",
            NetworkEvent::NetworkConnectionDenied { .. } => "NetworkConnectionDenied",
            NetworkEvent::NetworkConnectionClosed { .. } => "NetworkConnectionClosed",
            NetworkEvent::NetworkDnsDenied { .. } => "NetworkDnsDenied",
        }
    }
}

/// Where the network layer's events go: the event bus and `network_events`.
pub trait NetworkEventSink: Send + Sync {
    fn record(&self, event: NetworkEvent);
}
