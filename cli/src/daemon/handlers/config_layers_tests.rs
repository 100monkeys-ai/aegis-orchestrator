// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/config/*` (AEGIS ADR-073, clauses 7 and 13): who reads and
//! writes a configuration layer, what a role that only reads is shown, and
//! what the routes refuse.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::config_layers::{admin_config_router, AdminConfigState, ConfigLayerStore};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::cluster::{
    ConfigScope, ConfigSnapshot, ConfigType, MergedConfig, NodeId,
};
use aegis_orchestrator_core::domain::iam::AegisRole;

const LAYERS: &str = "/v1/admin/config/layers";
const EFFECTIVE: &str = "/v1/admin/config/effective";
const NODE: &str = "7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b";

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// A layer as it is stored: a key, an address with a password, a path in the
/// secret store, and two plain fields.
fn stored() -> Value {
    json!({
        "llm": { "api_key": "sk-live-1", "model": "large" },
        "database": { "url": "postgres://aegis:hunter2@db.internal:5432/aegis" },
        "signing": { "source": "secret:kv/platform/signing#private" },
        "deploy_builtins": true,
    })
}

/// What `aegis:readonly` is shown of [`stored`].
fn shown_to_readonly() -> Value {
    json!({
        "llm": { "api_key": "[REDACTED]", "model": "large" },
        "database": { "url": "postgres://[REDACTED]@db.internal:5432/aegis" },
        "signing": { "source": "[REDACTED]" },
        "deploy_builtins": true,
    })
}

type Asked = (String, String, String);
type Written = (String, String, String, Value, String);

/// Holds the global layer only, and keeps what it was asked.
#[derive(Default)]
struct Layers {
    read: Mutex<Vec<Asked>>,
    written: Mutex<Vec<Written>>,
    merged: Mutex<Vec<(String, Option<String>, String)>>,
}

#[async_trait::async_trait]
impl ConfigLayerStore for Layers {
    async fn layer(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
    ) -> anyhow::Result<Option<ConfigSnapshot>> {
        self.read.lock().push((
            scope.to_string(),
            scope_key.to_string(),
            config_type.to_string(),
        ));
        Ok((*scope == ConfigScope::Global).then(|| ConfigSnapshot {
            scope: scope.clone(),
            scope_key: scope_key.to_string(),
            config_type: config_type.clone(),
            payload: stored(),
            version: "v1".to_string(),
            updated_at: at("2026-12-25T10:00:00Z"),
        }))
    }

    async fn put(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
        payload: Value,
        actor: &str,
    ) -> anyhow::Result<ConfigSnapshot> {
        self.written.lock().push((
            scope.to_string(),
            scope_key.to_string(),
            config_type.to_string(),
            payload.clone(),
            actor.to_string(),
        ));
        Ok(ConfigSnapshot {
            scope: scope.clone(),
            scope_key: scope_key.to_string(),
            config_type: config_type.clone(),
            payload,
            version: "v2".to_string(),
            updated_at: at("2026-12-31T20:00:00Z"),
        })
    }

    async fn effective(
        &self,
        node: &NodeId,
        tenant: Option<&str>,
        config_type: &ConfigType,
    ) -> anyhow::Result<MergedConfig> {
        self.merged.lock().push((
            node.to_string(),
            tenant.map(str::to_string),
            config_type.to_string(),
        ));
        Ok(MergedConfig {
            payload: stored(),
            version: "merged-1".to_string(),
        })
    }
}

async fn served(layers: Option<Arc<Layers>>) -> String {
    serve(
        admin_config_router(AdminConfigState {
            layers: layers.map(|layers| layers as Arc<dyn ConfigLayerStore>),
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

fn asked(scope: &str, scope_key: &str, config_type: &str) -> Asked {
    (
        scope.to_string(),
        scope_key.to_string(),
        config_type.to_string(),
    )
}

#[tokio::test]
async fn every_operator_role_reads_a_layer_and_no_one_else_does() {
    let layers = Arc::new(Layers::default());
    let base = served(Some(layers.clone())).await;
    let path = format!("{LAYERS}?scope=global");
    for role in ["admin", "operator"] {
        let (status, headers, body) =
            send_with_headers(&base, &Method::GET, &path, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(headers["cache-control"], "no-store", "{role}");
        assert_eq!(
            body,
            json!([{
                "scope": "global",
                "scope_key": "",
                "config_type": "aegis-config",
                "payload": stored(),
                "version": "v1",
                "updated_at": "2026-12-25T10:00:00Z",
            }]),
            "{role}"
        );
    }
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body[0]["version"], "v1", "{body}");
    assert_eq!(layers.read.lock().len(), 3);

    for caller in ["consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::GET, &path, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
        assert_eq!(body["error"], "operator_required", "{caller}");
    }
    let (status, _) = send(&base, &Method::GET, &path, &None, None).await;
    assert_eq!(status, 401);
    assert_eq!(
        layers.read.lock().len(),
        3,
        "a refused caller reads nothing"
    );

    // A layer that is not held is an empty list, and the layer is named by
    // its scope, its key and its type, each as the store keeps it.
    let path = format!("{LAYERS}?scope=tenant&scope_key=acme&config_type=runtime_registry");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!([]));
    let path = format!("{LAYERS}?scope=node&target_id={NODE}");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        layers.read.lock()[3..],
        [
            asked("tenant", "acme", "runtime-registry"),
            asked("node", NODE, "aegis-config"),
        ]
    );
}

/// A role that only reads is shown no secret's value and no secret's path,
/// in a layer or in the merged configuration (AEGIS ADR-150 V8).
#[tokio::test]
async fn a_readonly_operator_is_shown_no_secret() {
    let layers = Arc::new(Layers::default());
    let base = served(Some(layers.clone())).await;

    let path = format!("{LAYERS}?scope=global");
    let (_, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(body[0]["payload"], shown_to_readonly(), "{body}");

    let path = format!("{EFFECTIVE}?node_id={NODE}&tenant_id=acme&config_type=runtime_registry");
    for role in ["admin", "operator"] {
        let (status, body) = send(&base, &Method::GET, &path, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(
            body,
            json!({ "payload": stored(), "version": "merged-1" }),
            "{role}"
        );
    }
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({ "payload": shown_to_readonly(), "version": "merged-1" })
    );
    let merged = (
        NODE.to_string(),
        Some("acme".to_string()),
        "runtime-registry".to_string(),
    );
    assert_eq!(
        *layers.merged.lock(),
        [merged.clone(), merged.clone(), merged]
    );

    for caller in ["consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::GET, &path, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
    }
    let (status, _) = send(&base, &Method::GET, &path, &None, None).await;
    assert_eq!(status, 401);
    for query in [
        "",
        "node_id=worker-7",
        "tenant_id=acme",
        "node_id=7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b&config_type=node-config",
        "node_id=7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b&tenant_id=Not%20A%20Tenant",
        "node_id=7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b&layer=global",
    ] {
        let path = format!("{EFFECTIVE}?{query}");
        let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{query}: {body}");
    }
    assert_eq!(
        layers.merged.lock().len(),
        3,
        "a refused request merges nothing"
    );
}

/// AEGIS ADR-073 §3e and §5b: `aegis:admin` alone writes the global layer,
/// `aegis:admin` and `aegis:operator` write a tenant's and a node's, and
/// `aegis:readonly` writes none. The store is told who writes.
#[tokio::test]
async fn only_an_admin_writes_the_global_layer_and_no_readonly_operator_writes_any() {
    let layers = Arc::new(Layers::default());
    let base = served(Some(layers.clone())).await;
    let payload = json!({ "deploy_builtins": false });
    let global = Some(json!({
        "scope": "global",
        "scope_key": "global",
        "config_type": "aegis_config",
        "payload": payload,
    }));
    let tenant = Some(json!({ "scope": "tenant", "scope_key": "acme", "payload": payload }));

    for body in [&global, &tenant] {
        let (status, _) = send(&base, &Method::PUT, LAYERS, body, None).await;
        assert_eq!(status, 401);
        for caller in ["readonly", "consumer", "tenant", "service"] {
            let (status, answer) = send(&base, &Method::PUT, LAYERS, body, Some(caller)).await;
            assert_eq!(status, 403, "{caller}: {answer}");
        }
    }
    let (status, answer) = send(&base, &Method::PUT, LAYERS, &global, Some("operator")).await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["error"], "admin_required", "{answer}");
    assert!(layers.written.lock().is_empty(), "a refused caller wrote");

    let (status, answer) = send(&base, &Method::PUT, LAYERS, &tenant, Some("operator")).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer,
        json!({
            "scope": "tenant",
            "scope_key": "acme",
            "config_type": "aegis-config",
            "payload": payload,
            "version": "v2",
            "updated_at": "2026-12-31T20:00:00Z",
        })
    );
    let (status, answer) = send(&base, &Method::PUT, LAYERS, &global, Some("admin")).await;
    assert_eq!(status, 200, "{answer}");
    let node = Some(json!({
        "scope": "node",
        "scope_key": NODE,
        "config_type": "runtime-registry",
        "payload": {},
    }));
    let (status, answer) = send(&base, &Method::PUT, LAYERS, &node, Some("admin")).await;
    assert_eq!(status, 200, "{answer}");

    let by = |role: AegisRole| operator(role).sub;
    let written = |scope: &str, key: &str, config_type: &str, payload: &Value, by: String| {
        (
            scope.to_string(),
            key.to_string(),
            config_type.to_string(),
            payload.clone(),
            by,
        )
    };
    assert_eq!(
        *layers.written.lock(),
        [
            written(
                "tenant",
                "acme",
                "aegis-config",
                &payload,
                by(AegisRole::Operator)
            ),
            // The global layer has one key, the empty one.
            written("global", "", "aegis-config", &payload, by(AegisRole::Admin)),
            written(
                "node",
                NODE,
                "runtime-registry",
                &json!({}),
                by(AegisRole::Admin)
            ),
        ]
    );
}

/// A request that names no layer, or a layer no node would read, is refused
/// and reaches no store.
#[tokio::test]
async fn a_request_the_routes_cannot_serve_as_asked_is_refused() {
    let layers = Arc::new(Layers::default());
    let base = served(Some(layers.clone())).await;
    let payload = json!({ "deploy_builtins": false });
    for body in [
        json!({ "scope": "cluster", "scope_key": "acme", "payload": payload }),
        json!({ "scope": "tenant", "payload": payload }),
        json!({ "scope": "tenant", "scope_key": "", "payload": payload }),
        json!({ "scope": "tenant", "scope_key": "Not A Tenant", "payload": payload }),
        json!({ "scope": "node", "scope_key": "worker-7", "payload": payload }),
        json!({ "scope": "global", "scope_key": "acme", "payload": payload }),
        json!({ "scope": "tenant", "scope_key": "acme" }),
        json!({ "scope": "tenant", "scope_key": "acme", "payload": [payload] }),
        json!({ "scope": "tenant", "scope_key": "acme", "payload": "deploy_builtins" }),
        json!({
            "scope": "tenant",
            "scope_key": "acme",
            "config_type": "node-config",
            "payload": payload,
        }),
        json!({ "scope": "tenant", "scope_key": "acme", "payload": payload, "force": true }),
    ] {
        let (status, answer) = send(
            &base,
            &Method::PUT,
            LAYERS,
            &Some(body.clone()),
            Some("admin"),
        )
        .await;
        assert_eq!(status, 400, "{body}: {answer}");
    }
    // A layer whose security contexts no node could read (zaru ITEM-2125).
    let unreadable = Some(json!({
        "scope": "tenant",
        "scope_key": "acme",
        "payload": { "security_contexts": [{ "name": "npm-only", "denylist": ["cmd.run"] }] },
    }));
    let (status, answer) = send(&base, &Method::PUT, LAYERS, &unreadable, Some("admin")).await;
    assert_eq!(status, 400, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("npm-only"),
        "{answer}"
    );
    // Every node of a database shares one set of security contexts.
    let for_one_node = Some(json!({
        "scope": "node",
        "scope_key": "7b0c6f0e-3c0c-4f43-9a51-0f4a0d1f7a11",
        "payload": { "security_contexts": [{ "name": "npm-only" }] },
    }));
    let (status, answer) = send(&base, &Method::PUT, LAYERS, &for_one_node, Some("admin")).await;
    assert_eq!(status, 400, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("global layer"),
        "{answer}"
    );
    assert!(
        layers.written.lock().is_empty(),
        "a refused layer was stored"
    );

    for query in [
        "",
        "scope=cluster",
        "scope=tenant",
        "scope=node&scope_key=worker-7",
        "scope=global&scope_key=acme",
        "scope=global&config_type=node-config",
        "scope=global&layer_id=1",
    ] {
        let path = format!("{LAYERS}?{query}");
        let (status, answer) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{query}: {answer}");
    }
    assert!(
        layers.read.lock().is_empty(),
        "a refused request read a layer"
    );
}

#[tokio::test]
async fn a_layer_is_read_and_written_only_and_a_node_without_a_database_says_so() {
    let base = served(Some(Arc::new(Layers::default()))).await;
    for method in [Method::POST, Method::PATCH, Method::DELETE] {
        let (status, _) = send(&base, &method, LAYERS, &None, Some("admin")).await;
        assert_eq!(status, 405, "{method}");
    }
    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        let (status, _) = send(&base, &method, EFFECTIVE, &None, Some("admin")).await;
        assert_eq!(status, 405, "{method}");
    }

    let base = served(None).await;
    let path = format!("{LAYERS}?scope=global");
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 503);
    let path = format!("{EFFECTIVE}?node_id={NODE}");
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 503);
    let tenant = Some(json!({
        "scope": "tenant",
        "scope_key": "acme",
        "payload": { "deploy_builtins": false },
    }));
    let (status, _) = send(&base, &Method::PUT, LAYERS, &tenant, Some("admin")).await;
    assert_eq!(status, 503);
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("consumer")).await;
    assert_eq!(status, 403, "the role is checked first");
}
