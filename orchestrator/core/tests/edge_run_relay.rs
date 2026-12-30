// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stream of a run on an edge host through the relay, over real gRPC
//! connections (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11;
//! zaru ITEM-907).

mod edge_run_support;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::cluster::NodeTokenIssuer;
use aegis_orchestrator_core::domain::cluster::NodeRole;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::shared_kernel::NodeId;
use aegis_orchestrator_core::infrastructure::cluster::{
    node_envelope, GrpcPeerTransport, NodeEnvelopeVerifier, NodeKeys, SelfIssuedToken,
};
use aegis_orchestrator_core::infrastructure::edge::runs_orders::EdgeRunOrder;
use aegis_orchestrator_core::infrastructure::edge::service_tickets::EnrolledHosts;
use aegis_orchestrator_core::infrastructure::edge::service_transit::{
    EdgeRunRelay, COLLECT, COLLECTOR_METADATA,
};
use aegis_orchestrator_core::infrastructure::edge::service_uplink::RelayCollector;
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::network_layer::run::SidecarRuntime;
use base64::Engine;
use ed25519_dalek::SigningKey;
use edge_run_support::{accepted, core, dial, ended, refusal, told_to_listen, within};
use edge_run_support::{ask_for_many_ports, dial_narrow, one_stream_is_left};
use edge_run_support::{wire, Core, OneEdge, Opened, LOOK_EVERY};
use prost::Message;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::metadata::BinaryMetadataValue;
use tonic::{Code, Request};
use uuid::Uuid;
use wire::edge_run_network_client::EdgeRunNetworkClient;
use wire::edge_run_network_server::EdgeRunNetworkServer;

const KEY: &str = "edge-run-relay-test-key";

/// A Transit stand-in that really verifies: a keyed digest under v1.
struct KeyedTransit;

#[async_trait::async_trait]
impl SecretStore for KeyedTransit {
    async fn read(
        &self,
        _: &str,
        _: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        unimplemented!("not asked by a relay")
    }
    async fn write(
        &self,
        _: &str,
        _: &str,
        _: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        unimplemented!("not asked by a relay")
    }
    async fn generate_dynamic(
        &self,
        _: &str,
        _: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        unimplemented!("not asked by a relay")
    }
    async fn renew_lease(&self, _: &str, _: Duration) -> Result<Duration, SecretsError> {
        unimplemented!("not asked by a relay")
    }
    async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
        unimplemented!("not asked by a relay")
    }
    async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        let mac = Sha256::new()
            .chain_update(key.as_bytes())
            .chain_update(data)
            .finalize();
        let mac = base64::engine::general_purpose::STANDARD.encode(mac);
        Ok(format!("vault:v1:{mac}"))
    }
    async fn transit_verify(
        &self,
        key: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        Ok(signature == self.transit_sign(key, data).await?)
    }
    async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
        unimplemented!("not asked by a relay")
    }
    async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
        unimplemented!("not asked by a relay")
    }
}

/// The nodes of the cluster, all with one key.
struct Nodes(Vec<Uuid>);

#[async_trait::async_trait]
impl NodeKeys for Nodes {
    async fn public_key(&self, node_id: &NodeId) -> anyhow::Result<Option<Vec<u8>>> {
        let known = self.0.contains(&node_id.0);
        Ok(known.then(|| node_key().verifying_key().to_bytes().to_vec()))
    }
}

fn node_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn token_of(node: Uuid) -> SelfIssuedToken {
    let issuer = NodeTokenIssuer::new(Arc::new(KeyedTransit), KEY.to_string());
    SelfIssuedToken::new(issuer, NodeId(node), NodeRole::Hybrid, String::new())
}

/// A relay with a runtime of its own, so that it can stop as a process does:
/// at once, with every connection it has.
struct Relay {
    address: SocketAddr,
    runtime: Option<Runtime>,
}

impl Relay {
    /// The relay of `core`, at `address`. `edges` is what it knows of the
    /// host. `other` is a node of the cluster too.
    async fn start(core: &Core, edges: Arc<OneEdge>, other: Uuid, address: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let envelopes = NodeEnvelopeVerifier::new(Arc::new(KeyedTransit), KEY.to_string());
        let service = EdgeRunRelay::new(
            EnrolledHosts::new(edges),
            Arc::new(envelopes),
            Arc::new(Nodes(vec![core.me, other])),
            Some(NodeId(core.me)),
            LOOK_EVERY,
        );
        // An earlier relay may still be letting go of the port.
        let listener = within(async {
            loop {
                let address = address.to_string();
                let bound = runtime.spawn(TcpListener::bind(address)).await.unwrap();
                match bound {
                    Ok(listener) => return listener,
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await;
        let address = listener.local_addr().unwrap();
        runtime.spawn(
            tonic::transport::Server::builder()
                .add_service(EdgeRunNetworkServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        Self {
            address,
            runtime: Some(runtime),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// `core` collects from the relay at `url` from here on.
fn collect(core: &Core, url: String) {
    let transport = GrpcPeerTransport::new(Arc::new(node_key()), Arc::new(token_of(core.me)));
    let collector = RelayCollector::new(url, Arc::new(transport), core.service.clone());
    tokio::spawn(async move { collector.run().await });
}

/// Open a stream as a host does, which tries on until it is accepted.
async fn dial_until_accepted(url: &str, ticket: &str, key: &SigningKey) -> Opened {
    within(async {
        loop {
            if let Ok((out, mut stream)) = dial(url, ticket, key).await {
                if accepted(&mut stream).await {
                    return (out, stream);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
}

/// The relay keeps nothing of a run. When it is gone and comes back, the core
/// collects from it again, and the host's stream is opened with the ticket it
/// has: the same run goes on, with the ports it had asked for.
#[tokio::test]
async fn a_relay_that_restarts_loses_no_run() {
    let core = core(Uuid::new_v4()).await;
    let other = Uuid::new_v4();
    let relay = Relay::start(&core, core.edges.clone(), other, "127.0.0.1:0").await;
    let (url, address) = (relay.url(), relay.address.to_string());
    collect(&core, url.clone());
    let open = core.open_run().await;
    let (_out, mut stream) = dial_until_accepted(&url, &open.ticket, &core.host_key).await;
    let sidecar = within(open.starting).await.unwrap().unwrap();
    let (mut control, _) = within(open.control.accept()).await.unwrap();
    control.write_all(b"udp 53\n").await.unwrap();
    told_to_listen(&mut stream, &[Listen::Udp(53)]).await;

    drop(relay);
    ended(&mut stream).await;
    let refused = dial(&url, &open.ticket, &core.host_key).await;
    assert!(refused.is_err(), "the relay is gone");
    let _relay = Relay::start(&core, core.edges.clone(), other, &address).await;
    let (_out, mut stream) = dial_until_accepted(&url, &open.ticket, &core.host_key).await;
    told_to_listen(&mut stream, &[Listen::Udp(53)]).await;

    let runs = core.runs.clone();
    let ending = tokio::spawn(async move { runs.remove(&sidecar).await });
    let order = core.next_order().await;
    assert_eq!(order, EdgeRunOrder::Close { run: open.run });
    ending.await.unwrap().unwrap();
    ended(&mut stream).await;
}

/// The relay looks the host up itself, and so does the core behind it: either
/// one cuts the stream of a host it finds revoked, and refuses the next.
#[tokio::test]
async fn a_host_revoked_meanwhile_is_cut_and_refused_on_either_side_of_the_relay() {
    for at_the_relay in [true, false] {
        let core = core(Uuid::new_v4()).await;
        let edges = OneEdge::new(core.edge, &core.host_key);
        let relay = Relay::start(&core, edges.clone(), Uuid::new_v4(), "127.0.0.1:0").await;
        collect(&core, relay.url());
        let open = core.open_run().await;
        let key = &core.host_key;
        let (_out, mut stream) = dial_until_accepted(&relay.url(), &open.ticket, key).await;

        let (revoked, refused_with) = if at_the_relay {
            (&edges, Code::PermissionDenied)
        } else {
            // The relay is told no more than that nobody took the stream.
            (&core.edges, Code::Unavailable)
        };
        revoked.revoke();
        ended(&mut stream).await;
        let refused = dial(&relay.url(), &open.ticket, key).await;
        assert_eq!(
            refusal(refused),
            refused_with,
            "at the relay: {at_the_relay}"
        );
    }
}

/// The calls that wait for streams are few, so one host has one of them at a
/// time: a second stream it opens meanwhile is refused, and is taken once the
/// first is out of the way.
#[tokio::test]
async fn a_relay_joins_one_stream_of_a_host_at_a_time() {
    let core = core(Uuid::new_v4()).await;
    let edges = core.edges.clone();
    let relay = Relay::start(&core, edges, Uuid::new_v4(), "127.0.0.1:0").await;
    let open = core.open_run().await;
    let (url, key) = (relay.url(), &core.host_key);
    // Nothing collects yet, so the stream that waits is not taken in time.
    let (one, other) = tokio::join!(
        dial(&url, &open.ticket, key),
        dial(&url, &open.ticket, key)
    );
    let told = [refusal(one), refusal(other)];
    assert!(told.contains(&Code::ResourceExhausted), "{told:?}");
    assert!(told.contains(&Code::Unavailable), "{told:?}");

    collect(&core, url.clone());
    dial_until_accepted(&url, &open.ticket, key).await;
}

/// A relay keeps the newest stream of a run alone, also for a host that reads
/// none of them.
#[tokio::test]
async fn a_relay_lets_go_of_the_streams_a_newer_one_replaced() {
    let core = core(Uuid::new_v4()).await;
    let edges = OneEdge::new(core.edge, &core.host_key);
    let relay = Relay::start(&core, edges.clone(), Uuid::new_v4(), "127.0.0.1:0").await;
    let (url, key) = (relay.url(), &core.host_key);
    collect(&core, url.clone());
    let open = core.open_run().await;
    let (_out, mut stream) = dial_until_accepted(&url, &open.ticket, key).await;
    within(open.starting).await.unwrap().unwrap();
    let _control = ask_for_many_ports(&open.control, &mut stream).await;

    let mut unread = Vec::new();
    within(async {
        while unread.len() < 6 {
            if let Ok((out, mut stream)) = dial_narrow(&url, &open.ticket, key).await {
                if accepted(&mut stream).await {
                    unread.push((out, stream));
                    continue;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    one_stream_is_left(&edges).await;
}

/// A host whose signature is not its own reaches no core.
#[tokio::test]
async fn a_relay_refuses_a_stranger_with_a_hosts_ticket() {
    let core = core(Uuid::new_v4()).await;
    let edges = core.edges.clone();
    let relay = Relay::start(&core, edges, Uuid::new_v4(), "127.0.0.1:0").await;
    let open = core.open_run().await;
    let stranger = SigningKey::from_bytes(&[6; 32]);
    let refused = dial(&relay.url(), &open.ticket, &stranger).await;
    assert_eq!(refusal(refused), Code::PermissionDenied);
}

/// What collects from a relay is given the streams of runs, and a relay is
/// reached from outside: its own core alone may.
#[tokio::test]
async fn only_its_own_core_collects_from_a_relay() {
    let core = core(Uuid::new_v4()).await;
    let other = Uuid::new_v4();
    let relay = Relay::start(&core, core.edges.clone(), other, "127.0.0.1:0").await;
    let url = relay.url();
    let ask = |envelope: Option<Vec<u8>>| {
        let url = url.clone();
        async move {
            let mut request = Request::new(futures::stream::pending::<wire::ToEdge>());
            if let Some(envelope) = envelope {
                let envelope = BinaryMetadataValue::from_bytes(&envelope);
                request
                    .metadata_mut()
                    .insert_bin(COLLECTOR_METADATA, envelope);
            }
            let mut client = EdgeRunNetworkClient::connect(url).await.unwrap();
            let answered = within(client.collect(request)).await;
            answered.map(|_| ()).map_err(|refused| refused.code())
        }
    };
    let envelope = |node: Uuid, key: SigningKey, payload: &'static [u8]| async move {
        let token = token_of(node).token().await.unwrap();
        Some(node_envelope::seal(&key, token, payload.to_vec()).encode_to_vec())
    };
    assert_eq!(ask(None).await, Err(Code::Unauthenticated));
    let forged = envelope(core.me, SigningKey::from_bytes(&[6; 32]), COLLECT).await;
    assert_eq!(ask(forged).await, Err(Code::Unauthenticated));
    let another = envelope(other, node_key(), COLLECT).await;
    assert_eq!(ask(another).await, Err(Code::PermissionDenied));
    let for_another_call = envelope(core.me, node_key(), b"probe").await;
    assert_eq!(ask(for_another_call).await, Err(Code::PermissionDenied));

    let own = envelope(core.me, node_key(), COLLECT).await;
    assert_eq!(ask(own.clone()).await, Ok(()));
    // Heard on the way and said again.
    assert_eq!(ask(own).await, Err(Code::Unauthenticated));
}
