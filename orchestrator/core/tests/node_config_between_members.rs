// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One member of a cluster asks another for the configuration file it started
//! with, over a real gRPC connection (AEGIS ADR-073 section 5b).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::cluster::{
    LocalConfigs, NodeTokenIssuer, PeerLocalConfigs,
};
use aegis_orchestrator_core::domain::cluster::{NodeId, NodeRole};
use aegis_orchestrator_core::domain::cluster_membership::{
    LeaseRenewal, LeaseSuperseded, NodeIncarnation, NodeJoin, NodeLease, NodeLeaseRepository,
    NodeProcess,
};
use aegis_orchestrator_core::domain::local_config::LocalConfig;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::infrastructure::aegis_node_config_proto::node_config_server::NodeConfigServer;
use aegis_orchestrator_core::infrastructure::cluster::{
    GrpcPeerTransport, NodeConfigService, NodeEnvelopeVerifier, NodeKeys, SelfIssuedToken,
};
use base64::Engine;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Code;

const KEY: &str = "node-config-test-key";
const CANARY: &str = "Mk7canary";
const LOADED_AT: &str = "2026-12-31T10:00:00.25Z";

/// A Transit stand-in that really verifies: a keyed digest under v1.
struct KeyedTransit;

#[async_trait::async_trait]
impl SecretStore for KeyedTransit {
    async fn read(
        &self,
        _: &str,
        _: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        unimplemented!("not asked here")
    }
    async fn write(
        &self,
        _: &str,
        _: &str,
        _: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        unimplemented!("not asked here")
    }
    async fn generate_dynamic(
        &self,
        _: &str,
        _: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        unimplemented!("not asked here")
    }
    async fn renew_lease(&self, _: &str, _: Duration) -> Result<Duration, SecretsError> {
        unimplemented!("not asked here")
    }
    async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
        unimplemented!("not asked here")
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
        unimplemented!("not asked here")
    }
    async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
        unimplemented!("not asked here")
    }
}

fn node_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

/// The nodes of the cluster, all with one key, each with a lease that is live
/// or not.
#[derive(Clone)]
struct Nodes(Vec<(NodeId, bool)>);

#[async_trait::async_trait]
impl NodeKeys for Nodes {
    async fn public_key(&self, node_id: &NodeId) -> anyhow::Result<Option<Vec<u8>>> {
        let known = self.0.iter().any(|(id, _)| id == node_id);
        Ok(known.then(|| node_key().verifying_key().to_bytes().to_vec()))
    }
}

#[async_trait::async_trait]
impl NodeLeaseRepository for Nodes {
    async fn join(&self, _: &NodeJoin) -> anyhow::Result<NodeIncarnation> {
        unimplemented!("not asked here")
    }
    async fn renew(
        &self,
        _: NodeProcess,
        _: Duration,
    ) -> anyhow::Result<Result<LeaseRenewal, LeaseSuperseded>> {
        unimplemented!("not asked here")
    }
    async fn leases(&self) -> anyhow::Result<Vec<NodeLease>> {
        let lease = |(node_id, live): &(NodeId, bool)| NodeLease {
            node_id: *node_id,
            incarnation: NodeIncarnation(1),
            live: *live,
            lease_expires_at: None,
            last_renewed_at: None,
            vrack_address: None,
            grpc_address: String::new(),
        };
        Ok(self.0.iter().map(lease).collect())
    }
}

/// How `node` calls the others, signing with `key`.
fn transport_of(node: NodeId, key: SigningKey) -> GrpcPeerTransport {
    let issuer = NodeTokenIssuer::new(Arc::new(KeyedTransit), KEY.to_string());
    let token = SelfIssuedToken::new(issuer, node, NodeRole::Hybrid, String::new());
    GrpcPeerTransport::new(Arc::new(key), Arc::new(token))
}

/// Serve `node`, which started with `file`, to `nodes`, and answer its address.
async fn serve(node: NodeId, file: Option<LocalConfig>, nodes: Nodes) -> String {
    let service = NodeConfigService::new(
        node,
        Arc::new(LocalConfigs::new(Some(node), file)),
        Arc::new(NodeEnvelopeVerifier::new(
            Arc::new(KeyedTransit),
            KEY.to_string(),
        )),
        Arc::new(nodes.clone()),
        Arc::new(nodes),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(NodeConfigServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    address
}

fn file() -> LocalConfig {
    let yaml = format!("spec: {{node: {{region: eu-1}}, note: {CANARY}}}");
    LocalConfig::of_file(&yaml, LOADED_AT.parse().unwrap())
}

fn refused_with(answer: anyhow::Result<Option<LocalConfig>>) -> Code {
    let error = answer.expect_err("the node must refuse");
    match error.downcast_ref::<tonic::Status>() {
        Some(status) => status.code(),
        None => panic!("no status: {error:#}"),
    }
}

/// The file arrives as the node cleaned it, with the time it was read.
#[tokio::test]
async fn a_member_reads_the_file_another_started_with() {
    let (me, other) = (NodeId::new(), NodeId::new());
    let nodes = Nodes(vec![(me, true), (other, true)]);
    let address = serve(other, Some(file()), nodes).await;

    let read = transport_of(me, node_key())
        .local_config(&address, other)
        .await
        .unwrap()
        .expect("the node has a file");
    assert_eq!(read, file());
    assert!(read.content().contains("eu-1"), "{}", read.content());
    assert!(!read.content().contains(CANARY), "{}", read.content());
}

#[tokio::test]
async fn a_member_that_started_without_a_file_says_so() {
    let (me, other) = (NodeId::new(), NodeId::new());
    let nodes = Nodes(vec![(me, true), (other, true)]);
    let address = serve(other, None, nodes).await;
    let transport = transport_of(me, node_key());
    let read = transport.local_config(&address, other).await;
    assert_eq!(read.unwrap(), None);
}

/// The file goes to a node that is in the cluster now, and proves it.
#[tokio::test]
async fn a_node_that_is_no_live_member_is_refused() {
    let (gone, other) = (NodeId::new(), NodeId::new());
    let nodes = Nodes(vec![(gone, false), (other, true)]);
    let address = serve(other, Some(file()), nodes).await;

    let without_a_lease = transport_of(gone, node_key());
    let answer = without_a_lease.local_config(&address, other).await;
    assert_eq!(refused_with(answer), Code::PermissionDenied);

    let stranger = transport_of(NodeId::new(), node_key());
    let answer = stranger.local_config(&address, other).await;
    assert_eq!(refused_with(answer), Code::Unauthenticated);

    let with_another_key = transport_of(other, SigningKey::from_bytes(&[6; 32]));
    let answer = with_another_key.local_config(&address, other).await;
    assert_eq!(refused_with(answer), Code::Unauthenticated);
}

/// An address can pass to another node. Its file is never shown as the file of
/// the node that was asked for.
#[tokio::test]
async fn a_node_does_not_answer_for_another() {
    let (me, other) = (NodeId::new(), NodeId::new());
    let nodes = Nodes(vec![(me, true), (other, true)]);
    let address = serve(other, Some(file()), nodes).await;
    let answer = transport_of(me, node_key())
        .local_config(&address, NodeId::new())
        .await;
    assert_eq!(refused_with(answer), Code::FailedPrecondition);
}

#[tokio::test]
async fn a_node_that_is_away_is_an_error_and_not_a_node_without_a_file() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let transport = transport_of(NodeId::new(), node_key());
    let answer = transport.local_config(&address, NodeId::new()).await;
    assert!(answer.is_err(), "{answer:?}");
}
