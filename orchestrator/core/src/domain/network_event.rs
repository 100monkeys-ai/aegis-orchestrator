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
use crate::domain::workspace_secrets::SecretRef;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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

    /// When it happened.
    pub fn at(&self) -> DateTime<Utc> {
        match self {
            NetworkEvent::NetworkConnectionAllowed { at, .. }
            | NetworkEvent::NetworkConnectionDenied { at, .. }
            | NetworkEvent::NetworkConnectionClosed { at, .. }
            | NetworkEvent::NetworkDnsDenied { at, .. } => *at,
        }
    }

    /// The host it names: a connection's, where it named one, or the name
    /// the run's DNS refused.
    pub fn host(&self) -> Option<&str> {
        match self {
            NetworkEvent::NetworkConnectionAllowed { host, .. }
            | NetworkEvent::NetworkConnectionClosed { host, .. } => Some(host.as_str()),
            NetworkEvent::NetworkConnectionDenied { host, .. } => host.as_deref(),
            NetworkEvent::NetworkDnsDenied { name, .. } => Some(name.as_str()),
        }
    }

    /// The port of its connection; a name the run's DNS refused has none.
    pub fn port(&self) -> Option<u16> {
        match self {
            NetworkEvent::NetworkConnectionAllowed { port, .. }
            | NetworkEvent::NetworkConnectionDenied { port, .. }
            | NetworkEvent::NetworkConnectionClosed { port, .. } => Some(*port),
            NetworkEvent::NetworkDnsDenied { .. } => None,
        }
    }
}

/// Where the network layer's events go: the event bus and `network_events`.
pub trait NetworkEventSink: Send + Sync {
    fn record(&self, event: NetworkEvent);
}

/// What the network layer carried and refused for one container since it
/// was bound (ADR-169 D11). A failing step's own output says it, so its
/// author reads what was refused where the step failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSummary {
    /// The connections carried.
    pub allowed: u64,
    /// What was refused, each once, in the order met: `host:port`, or the
    /// name alone where the run's DNS refused it.
    pub denied: Vec<String>,
    /// The refusals past [`Self::MOST_DENIED`], which are not named.
    pub denied_further: u64,
}

impl NetworkSummary {
    /// The most refusals a summary names; the rest are counted.
    pub const MOST_DENIED: usize = 20;

    /// One more connection was carried.
    pub fn allow(&mut self) {
        self.allowed += 1;
    }

    /// A connection to `host` on `port` was refused, or the name `host` by
    /// the run's DNS. The container chose the name: one that is no host
    /// name is not kept, so it writes no line of its own into an output.
    pub fn deny(&mut self, host: Option<&str>, port: Option<u16>) {
        let host = match host {
            None => "(no host named)",
            Some(host) if is_host_name(host) => host,
            Some(_) => "(not a host name)",
        };
        let entry = match port {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        if self.denied.contains(&entry) {
            return;
        }
        if self.denied.len() < Self::MOST_DENIED {
            self.denied.push(entry);
        } else {
            self.denied_further += 1;
        }
    }

    /// The summary as a container's result and output show it. A refused
    /// name that holds the value of one of `secrets` is not shown: a
    /// container can put a secret it was given into a name it asks for.
    pub fn shown(&self, secrets: &HashMap<SecretRef, String>) -> NetworkSummary {
        let holds_a_secret = |entry: &str| {
            let entry = entry.to_ascii_lowercase();
            secrets
                .values()
                .any(|value| !value.is_empty() && entry.contains(&value.to_ascii_lowercase()))
        };
        let mut denied: Vec<String> = Vec::new();
        for entry in &self.denied {
            let name = if holds_a_secret(entry) {
                "(a name that holds a secret)"
            } else {
                entry.as_str()
            };
            if !denied.iter().any(|shown| shown == name) {
                denied.push(name.to_string());
            }
        }
        NetworkSummary {
            allowed: self.allowed,
            denied,
            denied_further: self.denied_further,
        }
    }

    /// The line a container's output ends with when it was refused
    /// anything; `None` when it was refused nothing. It names what
    /// [`Self::shown`] does.
    pub fn said(&self, secrets: &HashMap<SecretRef, String>) -> Option<String> {
        if self.denied.is_empty() {
            return None;
        }
        let shown = self.shown(secrets);
        let more = match shown.denied_further {
            0 => String::new(),
            further => format!(" and {further} more"),
        };
        Some(format!(
            "[aegis] The network layer refused this container: {}{more}.\n",
            shown.denied.join(", ")
        ))
    }
}

/// Whether `host` reads as a host name or an address: letters, digits,
/// `.`, `-`, `_` and `:`, and no longer than a name may be.
fn is_host_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

#[cfg(test)]
mod tests {
    use super::NetworkSummary;
    use crate::domain::workspace_secrets::SecretRef;
    use std::collections::HashMap;

    #[test]
    fn each_refused_host_is_named_once_and_the_rest_are_counted() {
        let mut summary = NetworkSummary::default();
        assert_eq!(summary.said(&HashMap::new()), None);
        summary.allow();
        summary.deny(Some("example.org"), Some(443));
        summary.deny(Some("example.org"), Some(443));
        summary.deny(Some("db.example.org"), None);
        summary.deny(None, Some(25));
        summary.deny(Some("a\nforged line"), Some(80));
        assert_eq!(
            summary.said(&HashMap::new()).unwrap(),
            "[aegis] The network layer refused this container: example.org:443, db.example.org, \
             (no host named):25, (not a host name):80.\n"
        );
        for n in 0..NetworkSummary::MOST_DENIED {
            summary.deny(Some(&format!("h{n}.example.org")), None);
        }
        assert_eq!(summary.denied.len(), NetworkSummary::MOST_DENIED);
        assert_eq!(summary.denied_further, 4);
        let said = summary.said(&HashMap::new()).unwrap();
        assert!(said.ends_with(" and 4 more.\n"), "{said}");
    }

    #[test]
    fn a_refused_name_that_holds_a_secret_is_not_shown() {
        let secret = SecretRef::parse("deploy/key#token").unwrap();
        let secrets = HashMap::from([(secret, "T0kenValue".to_string())]);
        let mut summary = NetworkSummary::default();
        summary.deny(Some("t0kenvalue.example.org"), None);
        summary.deny(Some("example.org"), Some(443));
        assert_eq!(
            summary.said(&secrets).unwrap(),
            "[aegis] The network layer refused this container: \
             (a name that holds a secret), example.org:443.\n"
        );
    }

    #[test]
    fn what_a_result_shows_holds_no_refused_name_with_a_secret_in_it() {
        let secret = SecretRef::parse("deploy/key#token").unwrap();
        let secrets = HashMap::from([(secret, "T0kenValue".to_string())]);
        let mut summary = NetworkSummary::default();
        summary.allow();
        summary.deny(Some("t0kenvalue.example.org"), None);
        summary.deny(Some("a.t0kenvalue.example.org"), Some(443));
        summary.deny(Some("example.org"), Some(443));
        let shown = summary.shown(&secrets);
        assert_eq!(shown.allowed, 1);
        assert_eq!(
            shown.denied,
            ["(a name that holds a secret)", "example.org:443"]
        );
        assert_eq!(shown.denied_further, 0);
        assert_eq!(summary.shown(&HashMap::new()), summary);
    }
}
