// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/nodes/{node_id}/drain` (AEGIS ADR-152, Update
//! `node-drain-2027-01-01`): who orders and ends a drain, who sees it, and
//! what the routes answer.

use std::sync::Arc;

use parking_lot::Mutex;
use reqwest::Method;
use serde_json::json;

use super::node_drain::{node_drain_router, NodeDrainState};
use super::test_support::{
    consumer, identity_provider, operator, send, serve, service_account, tenant_user,
};
use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::cluster_membership::{
    DrainAct, DrainOrder, DrainView, NodeDrainRepository,
};
use aegis_orchestrator_core::domain::iam::AegisRole;

const NODE: &str = "7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b";
const LAST: &str = "0d9a5a1c-6d6e-4f0e-8a0b-5f2f4c3b2a19";

/// Two nodes: [`NODE`], and [`LAST`], which may not be drained.
#[derive(Default)]
struct Drains {
    order: Mutex<Option<DrainOrder>>,
    by: Mutex<Vec<(&'static str, String)>>,
}

#[async_trait::async_trait]
impl NodeDrainRepository for Drains {
    async fn order(&self, node: NodeId, operator: &str) -> anyhow::Result<DrainAct> {
        if node.to_string() == LAST {
            return Ok(DrainAct::LastNode);
        }
        if node.to_string() != NODE {
            return Ok(DrainAct::UnknownNode);
        }
        self.by.lock().push(("order", operator.to_string()));
        *self.order.lock() = Some(DrainOrder {
            ordered_by: operator.to_string(),
            ordered_at: "2027-01-01T02:00:00Z".parse().unwrap(),
        });
        Ok(DrainAct::Changed)
    }
    async fn end(&self, node: NodeId, operator: &str) -> anyhow::Result<DrainAct> {
        if node.to_string() != NODE {
            return Ok(DrainAct::UnknownNode);
        }
        self.by.lock().push(("end", operator.to_string()));
        self.order.lock().take();
        Ok(DrainAct::Changed)
    }
    async fn view(&self, node: NodeId) -> anyhow::Result<Option<DrainView>> {
        Ok((node.to_string() == NODE).then(|| DrainView {
            order: self.order.lock().clone(),
            runs: 2,
            states: 1,
            edge_streams: 3,
            others_lend_room: false,
        }))
    }
}

async fn served(drains: Option<Arc<Drains>>) -> String {
    serve(
        node_drain_router(NodeDrainState {
            drains: drains.map(|drains| drains as Arc<dyn NodeDrainRepository>),
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), "node:drain"),
            ("tenant", tenant_user("u-2", "acme"), "node:drain"),
            ("service", service_account(), "node:drain"),
        ])),
        None,
    )
    .await
}

fn path(node: &str) -> String {
    format!("/v1/admin/nodes/{node}/drain")
}

#[tokio::test]
async fn an_operator_who_may_write_orders_a_drain_and_ends_it() {
    let drains = Arc::new(Drains::default());
    let base = served(Some(drains.clone())).await;
    for method in [Method::POST, Method::DELETE] {
        for who in ["readonly", "consumer", "tenant", "service"] {
            let (status, body) = send(&base, &method, &path(NODE), &None, Some(who)).await;
            assert_eq!(status, 403, "{method} as {who}: {body}");
        }
        let (status, _) = send(&base, &method, &path(NODE), &None, None).await;
        assert_eq!(status, 401, "{method}");
    }
    assert!(drains.by.lock().is_empty(), "a refused caller did it");

    for (who, role) in [
        ("admin", AegisRole::Admin),
        ("operator", AegisRole::Operator),
    ] {
        let sub = operator(role).sub;
        let (status, body) = send(&base, &Method::POST, &path(NODE), &None, Some(who)).await;
        assert_eq!(status, 200, "{who}: {body}");
        assert_eq!(
            body,
            json!({
                "node_id": NODE,
                "draining": true,
                "ordered_by": sub,
                "ordered_at": "2027-01-01T02:00:00Z",
                "runs": 2,
                "states": 1,
                "edge_streams": 3,
                "empty": false,
                "others_lend_room": false,
            })
        );
        let (status, body) = send(&base, &Method::DELETE, &path(NODE), &None, Some(who)).await;
        assert_eq!(status, 200, "{who}: {body}");
        assert_eq!(body["draining"], false, "{body}");
        assert_eq!(body["ordered_by"], json!(null), "{body}");
        assert_eq!(
            drains.by.lock().split_off(0),
            [("order", sub.clone()), ("end", sub)]
        );
    }
}

#[tokio::test]
async fn every_operator_sees_a_drain_and_no_one_else_does() {
    let base = served(Some(Arc::new(Drains::default()))).await;
    for who in ["admin", "operator", "readonly"] {
        let (status, body) = send(&base, &Method::GET, &path(NODE), &None, Some(who)).await;
        assert_eq!(status, 200, "{who}: {body}");
        assert_eq!(body["draining"], false, "{body}");
    }
    for who in ["consumer", "tenant", "service"] {
        let (status, _) = send(&base, &Method::GET, &path(NODE), &None, Some(who)).await;
        assert_eq!(status, 403, "{who}");
    }
}

#[tokio::test]
async fn the_last_node_an_unknown_one_and_a_node_without_a_database_are_told_apart() {
    let base = served(Some(Arc::new(Drains::default()))).await;
    let unknown = uuid::Uuid::new_v4().to_string();
    for (method, node, expected) in [
        (Method::POST, LAST, 409),
        (Method::POST, unknown.as_str(), 404),
        (Method::DELETE, unknown.as_str(), 404),
        (Method::GET, unknown.as_str(), 404),
        (Method::POST, "worker-7", 400),
    ] {
        let (status, body) = send(&base, &method, &path(node), &None, Some("admin")).await;
        assert_eq!(status, expected, "{method} {node}: {body}");
        assert!(body["message"].is_string(), "{method} {node}: {body}");
    }
    let base = served(None).await;
    let (status, _) = send(&base, &Method::POST, &path(NODE), &None, Some("admin")).await;
    assert_eq!(status, 503);
}
