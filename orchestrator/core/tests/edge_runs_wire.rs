// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An isolated run's orders and messages between the orchestrator and an edge
//! host (ADR-117, Update of 2026-12-23, items 4 and 7; DEC-117 clause 10;
//! zaru ITEM-907).

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::Path;

use aegis_orchestrator_core::domain::edge_run::{
    ContainerEnd, ContainerOrder, OrderedOutput, RunFiles, RunOrder, ServiceNetworkOrder,
};
use aegis_orchestrator_core::domain::network_layer::Subnet;
use aegis_orchestrator_core::domain::node_config::SealConfig;
use aegis_orchestrator_core::infrastructure::aegis_edge_run_proto as wire;
use aegis_orchestrator_core::infrastructure::edge::command_seal::EDGE_COMMAND_TYP;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{FromEdge, ToEdge};
use aegis_orchestrator_core::infrastructure::edge::run_network_mux::{Act, Frame, Socket};
use aegis_orchestrator_core::infrastructure::edge::runs_orders::{
    self, ticket_to_sign, EdgeRunOrder, OrderReader, USED_ORDERS_FILE,
};
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use futures::executor::block_on;
use serde_json::json;
use uuid::Uuid;

/// A test key, used by no deployment.
const TEST_RSA_PRIVATE_PEM: &str = include_str!("fixtures/seal-test-rsa.pem");

/// The orchestrator's key, and the document an edge pins of it.
fn orchestrator() -> (SecurityTokenIssuer, String) {
    let issuer = SecurityTokenIssuer::new(
        TEST_RSA_PRIVATE_PEM,
        "https://c.example",
        &SealConfig::default(),
    )
    .unwrap();
    let mut pinned = issuer.jwks();
    pinned["iss"] = json!("https://c.example");
    (issuer, pinned.to_string())
}

/// [`runs_orders::order_args`] with a key held here, which signs at once.
fn order_args(
    issuer: &SecurityTokenIssuer,
    node_id: &str,
    order: EdgeRunOrder,
) -> anyhow::Result<serde_json::Value> {
    block_on(runs_orders::order_args(issuer, node_id, order))
}

/// The reader of a daemon that starts now on the state directory `dir`, which
/// holds a record of the orders it took.
fn reader(dir: &Path) -> OrderReader {
    let record = dir.join(USED_ORDERS_FILE);
    if !record.exists() {
        std::fs::write(&record, r#"{"ended":0,"ids":{}}"#).unwrap();
    }
    OrderReader::in_dir(dir, chrono::Utc::now().timestamp())
}

#[test]
fn a_host_reads_the_order_it_was_given() {
    let (issuer, pinned) = orchestrator();
    let dir = tempfile::tempdir().unwrap();
    let host = reader(dir.path());
    for order in [
        EdgeRunOrder::Stop {
            step: Uuid::new_v4(),
        },
        EdgeRunOrder::Close {
            run: Uuid::new_v4(),
        },
        EdgeRunOrder::Files {
            part: RunFiles {
                run: Uuid::new_v4(),
                tree: "a".repeat(64),
                first: true,
                last: false,
                files: Vec::new(),
            },
        },
        EdgeRunOrder::Join {
            order: ServiceNetworkOrder {
                run: Uuid::new_v4(),
                service: 2,
                subnet: Subnet::parse("10.90.0.32/28").unwrap(),
            },
        },
        EdgeRunOrder::Leave {
            run: Uuid::new_v4(),
            service: 2,
        },
    ] {
        let args = order_args(&issuer, "edge-1", order.clone()).unwrap();
        let read = host.read(Some(&pinned), "edge-1", &args);
        assert_eq!(read, Ok(order));
    }
}

/// An order to run a container that is given `secret`.
fn step_with(secret: &str) -> EdgeRunOrder {
    let order = Box::new(ContainerOrder {
        run: Uuid::new_v4(),
        step: Uuid::new_v4(),
        service: None,
        image: format!("example/tool@sha256:{}", "a".repeat(64)),
        entrypoint: None,
        command: vec!["true".to_string()],
        env: BTreeMap::from([("TOKEN".to_string(), secret.to_string())]),
        workdir: None,
        volume: None,
        tree: None,
        shared: Vec::new(),
        files: Vec::new(),
        stdin: None,
        run_as_user: None,
        read_only_root_filesystem: false,
        cpu_millis: None,
        memory_bytes: None,
        timeout_secs: None,
        address: Ipv4Addr::new(10, 90, 0, 3),
        nal_address: Ipv4Addr::new(10, 90, 0, 2),
        output: OrderedOutput {
            first: 1024,
            last: 1024,
            secrets: BTreeMap::new(),
        },
    });
    EdgeRunOrder::Run { order }
}

/// The command around an order has an id the process that sends it chose. The
/// same order in another command would run a finished step again, with its
/// secrets, or put a second run in the first one's place.
#[test]
fn an_order_is_taken_once_whatever_command_brings_it() {
    let (issuer, pinned) = orchestrator();
    let open = EdgeRunOrder::Open {
        order: RunOrder {
            run: Uuid::new_v4(),
            steps: Subnet::parse("10.90.0.0/28").unwrap(),
            services: Subnet::parse("10.90.0.16/28").unwrap(),
        },
        ticket: "a.b.c".to_string(),
    };
    let dir = tempfile::tempdir().unwrap();
    let host = reader(dir.path());
    for order in [open, step_with("s3cret")] {
        let args = order_args(&issuer, "edge-1", order.clone()).unwrap();
        let read = host.read(Some(&pinned), "edge-1", &args);
        assert_eq!(read, Ok(order.clone()));
        let again = host.read(Some(&pinned), "edge-1", &args);
        assert_eq!(again, Err("the order was already taken".to_string()));
        // Asked for anew, it is another order.
        let args = order_args(&issuer, "edge-1", order.clone()).unwrap();
        assert_eq!(host.read(Some(&pinned), "edge-1", &args), Ok(order));
    }
}

/// An order heard on the way and said again after the daemon has started
/// again would run the step a second time.
#[test]
fn an_order_taken_before_the_daemon_restarted_is_not_taken_again() {
    let (issuer, pinned) = orchestrator();
    let dir = tempfile::tempdir().unwrap();
    let args = order_args(&issuer, "edge-1", step_with("s3cret")).unwrap();
    let taken = reader(dir.path()).read(Some(&pinned), "edge-1", &args);
    assert!(taken.is_ok(), "{taken:?}");
    let again = reader(dir.path()).read(Some(&pinned), "edge-1", &args);
    assert_eq!(again, Err("the order was already taken".to_string()));

    // A daemon that has lost its record cannot tell, and takes none from
    // before it started.
    std::fs::remove_file(dir.path().join(USED_ORDERS_FILE)).unwrap();
    let now = chrono::Utc::now().timestamp();
    let lost = OrderReader::in_dir(dir.path(), now).read(Some(&pinned), "edge-1", &args);
    assert!(lost.is_err());
}

/// Neither a refusal, which goes back to the orchestrator and into its log,
/// nor an order in a log says what the order holds.
#[test]
fn no_word_about_an_order_holds_its_secrets() {
    let (issuer, pinned) = orchestrator();
    let said = format!("{:?}", step_with("s3cret"));
    assert!(
        said.starts_with("Run {") && !said.contains("s3cret"),
        "{said}"
    );

    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "iss": "https://c.example", "aud": "edge:edge-1",
        "iat": now, "exp": now + 60, "jti": Uuid::new_v4(),
        "order": { "stop": { "step": "s3cret" } },
    });
    let signed = block_on(issuer.sign_typed("aegis-edge-run-order+jwt", &claims)).unwrap();
    let args = json!({ "order": signed });
    let dir = tempfile::tempdir().unwrap();
    let refused = reader(dir.path()).read(Some(&pinned), "edge-1", &args);
    let refused = refused.unwrap_err();
    assert_eq!(refused, "this host's build cannot read the order");
}

/// Clause 10: a host runs a container for its orchestrator's order alone. The
/// command around it proves only that the controller sent it, which it does
/// for any tool a person names.
#[test]
fn an_order_nobody_signed_for_this_host_is_refused() {
    let (issuer, pinned) = orchestrator();
    let run = Uuid::new_v4();
    let order = EdgeRunOrder::Close { run };
    let args = order_args(&issuer, "edge-1", order).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let host = reader(dir.path());
    assert!(host.read(Some(&pinned), "edge-2", &args).is_err());
    assert!(host.read(None, "edge-1", &args).is_err());

    let plain = json!({ "order": { "close": { "run": run } } });
    assert!(host.read(Some(&pinned), "edge-1", &plain).is_err());
    let now = chrono::Utc::now().timestamp();
    let claims = |order: serde_json::Value| {
        json!({
            "iss": "https://c.example", "aud": "edge:edge-1",
            "iat": now, "exp": now + 60, "jti": Uuid::new_v4(), "order": order,
        })
    };
    // Signed by the same key, as something else.
    let command = claims(json!({ "close": { "run": run } }));
    let signed = block_on(issuer.sign_typed(EDGE_COMMAND_TYP, &command)).unwrap();
    let refused = host.read(Some(&pinned), "edge-1", &json!({ "order": signed }));
    assert!(refused.unwrap_err().contains("typ"));
    // Signed as an order, with more than this build knows.
    let newer = claims(json!({ "close": { "run": run, "keep_volume": true } }));
    let signed = block_on(issuer.sign_typed("aegis-edge-run-order+jwt", &newer)).unwrap();
    let refused = host.read(Some(&pinned), "edge-1", &json!({ "order": signed }));
    assert!(refused.unwrap_err().contains("cannot read"));
    // None of these used the order up.
    assert!(host.read(Some(&pinned), "edge-1", &args).is_ok());
}

#[test]
fn every_message_comes_through_the_wire_as_it_was() {
    let frame = |act| Frame { connection: 7, act };
    let acts = [
        Act::Open(Socket::Conn),
        Act::Open(Socket::Dial),
        Act::Data(vec![0, 255]),
        Act::Credit(9),
        Act::Finish,
        Act::Abort,
    ];
    for act in acts {
        let sent = FromEdge::Socket(frame(act.clone()));
        assert_eq!(wire::FromEdge::from(sent.clone()).try_into(), Ok(sent));
        let sent = ToEdge::Socket(frame(act));
        assert_eq!(wire::ToEdge::from(sent.clone()).try_into(), Ok(sent));
    }
    for error in [None, Some("the container was stopped".to_string())] {
        let sent = FromEdge::ContainerEnded(ContainerEnd {
            step: Uuid::new_v4(),
            exit_code: -1,
            stdout: "out".to_string(),
            stderr: "err".to_string(),
            duration_ms: 12,
            error,
        });
        assert_eq!(wire::FromEdge::from(sent.clone()).try_into(), Ok(sent));
    }
    let ports = BTreeSet::from([Listen::Udp(53), Listen::Tcp(3128), Listen::Tcp(443)]);
    for sent in [
        ToEdge::Listens(ports),
        ToEdge::ContainerEndedReceived(Uuid::new_v4()),
    ] {
        assert_eq!(wire::ToEdge::from(sent.clone()).try_into(), Ok(sent));
    }
}

#[test]
fn a_message_that_cannot_be_read_is_refused() {
    use wire::{from_edge, socket_frame, to_edge};
    let edge = |message| FromEdge::try_from(wire::FromEdge { message });
    assert!(edge(None).is_err());
    assert!(edge(Some(from_edge::Message::Hello(Default::default()))).is_err());
    assert!(edge(Some(from_edge::Message::ContainerEnded(Default::default()))).is_err());
    let no_socket = wire::SocketFrame {
        connection: 1,
        act: Some(socket_frame::Act::Open(0)),
    };
    assert!(edge(Some(from_edge::Message::Socket(no_socket))).is_err());
    let too_high = wire::Listens {
        tcp: vec![65_536],
        udp: Vec::new(),
    };
    let message = Some(to_edge::Message::Listens(too_high));
    assert!(ToEdge::try_from(wire::ToEdge { message }).is_err());
}

/// aegis-proto at the cut `proto-links-3` (aegis-architecture ITEM-457): an
/// edge may open a connection that carries a file of an ended container, and
/// name what became of each ordered path. This build orders no path, so it
/// takes no such connection, and it reads an end that names files as any other.
#[test]
fn a_file_of_an_ended_container_is_not_taken() {
    use wire::{from_edge, socket_frame};
    let file = wire::SocketFrame {
        connection: 1,
        act: Some(socket_frame::Act::OpenFile(wire::OpenFile {
            container_id: Uuid::new_v4().to_string(),
            path: 0,
        })),
    };
    let message = Some(from_edge::Message::Socket(file));
    assert!(FromEdge::try_from(wire::FromEdge { message }).is_err());

    let step = Uuid::new_v4();
    let ended = wire::ContainerEnded {
        container_id: step.to_string(),
        files: vec![wire::EndedFile {
            absent: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let message = Some(from_edge::Message::ContainerEnded(ended));
    let read = FromEdge::try_from(wire::FromEdge { message });
    let expected = FromEdge::ContainerEnded(ContainerEnd {
        step,
        exit_code: 0,
        stdout: String::new(),
        stderr: String::new(),
        duration_ms: 0,
        error: None,
    });
    assert_eq!(read, Ok(expected));
}

/// ADR-117, Update of 2026-12-24: to open a run's stream a host signs the
/// label, a zero byte and then the ticket, never the ticket alone.
#[test]
fn a_ticket_is_signed_under_its_label() {
    let signed = ticket_to_sign("a.b.c");
    assert_eq!(signed, b"aegis-edge-run-ticket-v1\0a.b.c".to_vec());
}
