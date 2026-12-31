// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/audit-log` (AEGIS ADR-073, clauses 10 and 13): who reads
//! it, what it asks of the log, and what it refuses.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde_json::json;

use super::audit_log::{admin_audit_log_router, AdminAuditLogState};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::admin_audit_log::{
    AuditLogEntry, AuditLogQuery, AuditLogReader,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use reqwest::Method;

const PATH: &str = "/v1/admin/audit-log";

/// Answers one entry and keeps what it was asked.
#[derive(Default)]
struct Recording {
    asked: Mutex<Vec<AuditLogQuery>>,
}

impl Recording {
    fn asked(&self) -> Vec<AuditLogQuery> {
        self.asked.lock().unwrap().clone()
    }
}

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

#[async_trait::async_trait]
impl AuditLogReader for Recording {
    async fn read(&self, query: &AuditLogQuery) -> Result<Vec<AuditLogEntry>, RepositoryError> {
        self.asked.lock().unwrap().push(query.clone());
        Ok(vec![AuditLogEntry {
            id: uuid::Uuid::nil(),
            actor_id: "op-1".to_string(),
            action: "rate_limit_override.put".to_string(),
            target_resource: "rate_limit_override:1".to_string(),
            before_state: None,
            after_state: Some(json!({ "limit_value": 5 })),
            created_at: at("2026-12-25T10:00:00Z"),
        }])
    }
}

async fn served(log: Option<Arc<Recording>>) -> String {
    serve(
        admin_audit_log_router(AdminAuditLogState {
            log: log.map(|log| log as Arc<dyn AuditLogReader>),
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), "agent:read"),
            ("tenant", tenant_user("u-2", "acme"), "agent:read"),
            ("service", service_account(), "agent:read"),
        ])),
        None,
    )
    .await
}

#[tokio::test]
async fn every_operator_role_reads_the_log_and_no_one_else_does() {
    let log = Arc::new(Recording::default());
    let base = served(Some(log.clone())).await;
    for role in ["admin", "operator", "readonly"] {
        let (status, body) = send(&base, &Method::GET, PATH, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(
            body,
            json!([{
                "id": "00000000-0000-0000-0000-000000000000",
                "actor_id": "op-1",
                "action": "rate_limit_override.put",
                "target_resource": "rate_limit_override:1",
                "before_state": null,
                "after_state": { "limit_value": 5 },
                "created_at": "2026-12-25T10:00:00Z",
            }])
        );
    }
    assert_eq!(log.asked().len(), 3);

    for caller in ["consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::GET, PATH, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
        assert_eq!(body["error"], "operator_required", "{caller}");
    }
    let (status, _) = send(&base, &Method::GET, PATH, &None, None).await;
    assert_eq!(status, 401);
    assert_eq!(log.asked().len(), 3, "a refused caller reads nothing");
}

/// AEGIS ADR-150 V8: a secret path is listed to `aegis:admin` and
/// `aegis:operator` only.
#[tokio::test]
async fn a_readonly_operator_is_answered_no_secret_path() {
    let log = Arc::new(Recording::default());
    let base = served(Some(log.clone())).await;
    for role in ["admin", "operator", "readonly"] {
        send(&base, &Method::GET, PATH, &None, Some(role)).await;
    }
    let hidden: Vec<bool> = log.asked().iter().map(|q| q.hide_secret_paths).collect();
    assert_eq!(hidden, [false, false, true]);
}

#[tokio::test]
async fn the_filters_and_the_page_reach_the_log() {
    let log = Arc::new(Recording::default());
    let base = served(Some(log.clone())).await;
    let path = format!(
        "{PATH}?actor=op-1&action=delete&target=override&from=2026-12-01&to=2026-12-24\
         &limit=50&offset=100"
    );
    let (status, headers, _) =
        send_with_headers(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200);
    assert_eq!(headers["cache-control"], "no-store");
    // A day as `to` is read to its end.
    let page = AuditLogQuery {
        actor: Some("op-1".to_string()),
        action: Some("delete".to_string()),
        target: Some("override".to_string()),
        from: Some(at("2026-12-01T00:00:00Z")),
        before: Some(at("2026-12-25T00:00:00Z")),
        limit: 50,
        offset: 100,
        hide_secret_paths: false,
    };
    let path = format!("{PATH}?from=2026-12-01T08:00:00Z&to=2026-12-01T09:30:00Z");
    send(&base, &Method::GET, &path, &None, Some("admin")).await;
    let hours = AuditLogQuery {
        actor: None,
        action: None,
        target: None,
        from: Some(at("2026-12-01T08:00:00Z")),
        before: Some(at("2026-12-01T09:30:00Z")),
        limit: 50,
        offset: 0,
        hide_secret_paths: false,
    };
    assert_eq!(log.asked(), [page, hours]);
}

/// A request that asks for too much, or for something the route does not
/// know, is refused: it is never answered with more or with other entries
/// than it asked for.
#[tokio::test]
async fn a_request_the_route_cannot_answer_as_asked_is_refused() {
    let log = Arc::new(Recording::default());
    let base = served(Some(log.clone())).await;
    for query in [
        "limit=1001",
        "limit=0",
        "limit=-1",
        "limit=all",
        "offset=-1",
        "offset=100001",
        "from=yesterday",
        "to=2026-13-01",
        "actor_id=op-1",
    ] {
        let path = format!("{PATH}?{query}");
        let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{query}: {body}");
    }
    assert!(log.asked().is_empty());
    let path = format!("{PATH}?limit=1000&offset=100000");
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "the largest page");
}

#[tokio::test]
async fn the_log_is_only_read_and_a_node_without_one_says_so() {
    let base = served(Some(Arc::new(Recording::default()))).await;
    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        let (status, _) = send(&base, &method, PATH, &None, Some("admin")).await;
        assert_eq!(status, 405, "{method}");
    }
    let base = served(None).await;
    let (status, _) = send(&base, &Method::GET, PATH, &None, Some("admin")).await;
    assert_eq!(status, 503);
    let (status, _) = send(&base, &Method::GET, PATH, &None, Some("consumer")).await;
    assert_eq!(status, 403, "the role is checked first");
}
