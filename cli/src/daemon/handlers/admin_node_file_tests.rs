// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/nodes/{node_id}/local-yaml` (AEGIS ADR-073 section 5b): who
//! reads the configuration file a node started with, which node is asked for
//! it, and the answers for no file, no answer and no such node.

use std::sync::Arc;

use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::admin_node_file::{admin_node_file_router, AdminNodeFileState, NodePlaces, Place};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::application::cluster::{LocalConfigs, PeerLocalConfigs};
use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::local_config::LocalConfig;

/// The node that answers the request.
const ME: &str = "11111111-2f0b-4d57-9a43-0c1d2e3f4a5b";
const PEER: &str = "22222222-2f0b-4d57-9a43-0c1d2e3f4a5b";
/// A member that does not answer.
const AWAY: &str = "33333333-2f0b-4d57-9a43-0c1d2e3f4a5b";
/// A member that started without a file.
const BARE: &str = "44444444-2f0b-4d57-9a43-0c1d2e3f4a5b";
/// In the registry, and no member of the cluster.
const EDGE: &str = "55555555-2f0b-4d57-9a43-0c1d2e3f4a5b";
const LOADED_AT: &str = "2026-12-31T10:00:00Z";
const CANARY: &str = "Mk7canary";

fn path(node: &str) -> String {
    format!("/v1/admin/nodes/{node}/local-yaml")
}

fn id(node: &str) -> NodeId {
    NodeId::from_string(node).unwrap()
}

fn file_of(region: &str) -> LocalConfig {
    let file = format!("spec: {{node: {{region: {region}}}, note: {CANARY}}}");
    LocalConfig::of_file(&file, LOADED_AT.parse().unwrap())
}

struct Places;

#[async_trait::async_trait]
impl NodePlaces for Places {
    async fn place_of(&self, node: &NodeId) -> anyhow::Result<Place> {
        let node = node.to_string();
        Ok(match node.as_str() {
            PEER | AWAY | BARE => Place::Member(format!("{node}:50056")),
            EDGE => Place::Elsewhere,
            _ => Place::Unknown,
        })
    }
}

/// The other members, and each address that was asked.
#[derive(Default)]
struct Peers(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl PeerLocalConfigs for Peers {
    async fn local_config(
        &self,
        address: &str,
        node: NodeId,
    ) -> anyhow::Result<Option<LocalConfig>> {
        self.0.lock().push(address.to_string());
        match node.to_string().as_str() {
            AWAY => anyhow::bail!("connection refused by 10.0.0.9"),
            BARE => Ok(None),
            _ => Ok(Some(file_of("eu-2"))),
        }
    }
}

async fn served(places: Option<Arc<dyn NodePlaces>>, peers: Option<Arc<Peers>>) -> String {
    let local_configs = LocalConfigs::new(Some(id(ME)), Some(file_of("eu-1")));
    if let Some(peers) = peers {
        local_configs.ask_peers_over(peers);
    }
    serve(
        admin_node_file_router(AdminNodeFileState {
            places,
            local_configs: Arc::new(local_configs),
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), "node:read node:list"),
            ("tenant", tenant_user("u-2", "acme"), "node:read node:list"),
            ("service", service_account(), "node:read node:list"),
        ])),
        None,
    )
    .await
}

/// A node of a cluster, and what it asks the other members.
async fn clustered() -> (String, Arc<Peers>) {
    let peers = Arc::new(Peers::default());
    let base = served(Some(Arc::new(Places)), Some(peers.clone())).await;
    (base, peers)
}

async fn read(base: &str, node: &str) -> (u16, Value) {
    send(base, &Method::GET, &path(node), &None, Some("admin")).await
}

/// The file of the node that answers and of any other member, for every
/// operator role, without its secrets for each.
#[tokio::test]
async fn every_operator_role_reads_the_file_a_node_started_with() {
    let (base, peers) = clustered().await;
    for role in ["admin", "operator", "readonly"] {
        for (node, region) in [(ME, "eu-1"), (PEER, "eu-2")] {
            let (status, headers, body) =
                send_with_headers(&base, &Method::GET, &path(node), &None, Some(role)).await;
            assert_eq!(status, 200, "{role}: {body}");
            assert_eq!(headers["cache-control"], "no-store", "{role}");
            assert_eq!(body["node_id"], node, "{role}");
            assert_eq!(body["loaded_at"], LOADED_AT, "{role}");
            let content = body["content"].as_str().unwrap();
            assert!(content.contains(region), "{role}: {content}");
            assert!(!content.contains(CANARY), "{role}: {content}");
        }
    }
    assert_eq!(
        *peers.0.lock(),
        vec![format!("{PEER}:50056"); 3],
        "a node asks the member itself, and never itself"
    );
}

#[tokio::test]
async fn no_one_but_an_operator_has_a_node_asked() {
    let (base, peers) = clustered().await;
    for node in [ME, PEER] {
        for caller in ["consumer", "tenant", "service"] {
            let (status, body) = send(&base, &Method::GET, &path(node), &None, Some(caller)).await;
            assert_eq!(status, 403, "{caller}: {body}");
            assert_eq!(body["error"], "operator_required", "{caller}");
        }
        let (status, _) = send(&base, &Method::GET, &path(node), &None, None).await;
        assert_eq!(status, 401);
    }
    assert!(peers.0.lock().is_empty());
}

/// A node with no file, one that does not answer and one nobody knows are
/// three answers.
#[tokio::test]
async fn no_file_no_answer_and_no_such_node_are_told_apart() {
    let (base, peers) = clustered().await;
    let (status, body) = read(&base, BARE).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({ "node_id": BARE, "content": null, "loaded_at": null })
    );

    let (status, body) = read(&base, AWAY).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "node_does_not_answer");
    assert!(!body.to_string().contains("10.0.0.9"), "{body}");
    assert_eq!(peers.0.lock().len(), 2);

    let (status, body) = read(&base, EDGE).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "node_does_not_answer");
    let (status, body) = read(&base, "66666666-2f0b-4d57-9a43-0c1d2e3f4a5b").await;
    assert_eq!(status, 404, "{body}");
    let (status, body) = read(&base, "worker-7").await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(peers.0.lock().len(), 2, "there was nobody to ask");
}

/// A node on its own shows its own file, also without a database, and says of
/// another that it does not answer, not that it has no file.
#[tokio::test]
async fn a_node_on_its_own_shows_its_own_file() {
    let base = served(None, None).await;
    let (status, body) = read(&base, ME).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = read(&base, PEER).await;
    assert_eq!(status, 503, "{body}");

    let base = served(Some(Arc::new(Places)), None).await;
    let (status, body) = read(&base, PEER).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "node_does_not_answer");
}

/// The file is read here and changed on the node alone.
#[tokio::test]
async fn no_route_changes_a_nodes_file() {
    let (base, _) = clustered().await;
    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        let (status, _) = send(&base, &method, &path(ME), &None, Some("admin")).await;
        assert_eq!(status, 405, "{method}");
    }
}
