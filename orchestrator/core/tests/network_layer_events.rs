// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D11: each event of the network layer is a domain event on
//! the event bus, of the category `network`, and belongs to its run.
//!
//! | What | Test |
//! |---|---|
//! | Published, each kind under its name, as its run's | `each_event_is_published_on_the_bus_as_its_run_s` |
//! | Read back from its JSON | `a_published_event_reads_back_from_its_json` |
//!
//! That each is stored in `network_events` is tested against PostgreSQL in
//! `cli/tests/network_events_store.rs`.

use std::net::{IpAddr, Ipv4Addr};

use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::network_decision::DenyReason;
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::domain::network_policy::{Protocol, TlsMode};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::network_layer::events::RecordedNetworkEvents;

fn context(run: uuid::Uuid) -> NetworkEventContext {
    NetworkEventContext {
        tenant_id: "t-a".to_string(),
        execution_id: run,
        state_name: Some("build".to_string()),
        container_role: "step".to_string(),
        workload_identity: None,
    }
}

/// One event of each kind, of the run `run`, in the order a connection
/// makes them.
fn each_kind(run: uuid::Uuid) -> Vec<NetworkEvent> {
    let at = chrono::Utc::now();
    let connection_id = uuid::Uuid::new_v4();
    vec![
        NetworkEvent::NetworkConnectionAllowed {
            context: context(run),
            connection_id,
            rule: "example.org:443".to_string(),
            host: "example.org".to_string(),
            port: 443,
            protocol: Some(Protocol::Tls),
            resolved_address: IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)),
            tls: TlsMode::Passthrough,
            at,
        },
        NetworkEvent::NetworkConnectionDenied {
            context: context(run),
            host: Some("other.example.org".to_string()),
            port: 443,
            protocol: Some(Protocol::Tls),
            reason: DenyReason::NotInPolicy,
            at,
        },
        NetworkEvent::NetworkConnectionClosed {
            context: context(run),
            connection_id,
            host: "example.org".to_string(),
            port: 443,
            bytes_in: 10,
            bytes_out: 20,
            duration_ms: 5,
            close_reason: "closed".to_string(),
            at,
        },
        NetworkEvent::NetworkDnsDenied {
            context: context(run),
            name: "db.example.org".to_string(),
            query_type: 1,
            count: 1,
            at,
        },
    ]
}

#[tokio::test]
async fn each_event_is_published_on_the_bus_as_its_run_s() {
    let bus = EventBus::new(16);
    let run = uuid::Uuid::new_v4();
    let mut all = bus.subscribe();
    let mut of_the_run = bus.subscribe_execution_domain(ExecutionId(run));
    // A node with no database: published, and nothing waits to be stored.
    let events = RecordedNetworkEvents::new(bus.clone(), None);
    let recorded = each_kind(run);
    for event in &recorded {
        events.record(event.clone());
    }
    let names = [
        "network_connection_allowed",
        "network_connection_denied",
        "network_connection_closed",
        "network_dns_denied",
    ];
    for (event, name) in recorded.iter().zip(names) {
        let published = all.recv().await.expect("the event is published");
        assert_eq!(published.category(), "network");
        assert_eq!(published.event_type_name(), name);
        assert_eq!(published.execution_id(), Some(ExecutionId(run)));
        assert_eq!(published.timestamp(), event.at());
        assert!(published.agent_id().is_none());
        match &published {
            DomainEvent::Network(inner) => assert_eq!(inner, event),
            other => panic!("not a network event: {other:?}"),
        }
        let seen = of_the_run.recv().await.expect("the run's own event");
        assert_eq!(seen.event_type_name(), name);
    }
    assert_eq!(events.not_stored(), 0);
}

#[test]
fn a_published_event_reads_back_from_its_json() {
    for event in each_kind(uuid::Uuid::new_v4()) {
        let json = serde_json::to_value(DomainEvent::Network(event.clone())).unwrap();
        assert_eq!(json["type"], "network");
        let back: DomainEvent = serde_json::from_value(json).unwrap();
        match back {
            DomainEvent::Network(read) => assert_eq!(read, event),
            other => panic!("not a network event: {other:?}"),
        }
    }
}
