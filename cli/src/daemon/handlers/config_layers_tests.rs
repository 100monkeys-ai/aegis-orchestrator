// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/config/*` (AEGIS ADR-073, clauses 7 and 13): who reads and
//! changes a configuration layer, what a role that only reads is shown, what
//! an edit leaves alone, and what the routes refuse.
//!
//! One test runs on a real PostgreSQL. CI sets `AEGIS_TEST_POSTGRES_URL`;
//! without it that test says it was skipped and passes.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::admin::usage_meter_tests::TestDb;
use super::config_layers::{admin_config_router, AdminConfigState, ConfigLayerStore};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::cluster::{
    ConfigScope, ConfigSnapshot, ConfigType, MergedConfig, NodeId,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::infrastructure::cluster::PgConfigLayerRepository;

const LAYERS: &str = "/v1/admin/config/layers";
const SCHEMA: &str = "/v1/admin/config/schema";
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
/// The layer, its payload, the version it takes the place of, and for whom.
type Written = (Asked, Value, Option<String>, String);

/// Holds the global layer only, as `v1`, and keeps what it was asked.
struct Layers {
    global: Value,
    /// Somebody else stores a layer between an edit's read and its write.
    overtaken: bool,
    read: Mutex<Vec<Asked>>,
    written: Mutex<Vec<Written>>,
    merged: Mutex<Vec<(String, Option<String>, String)>>,
}

impl Layers {
    fn holding(global: Value) -> Self {
        Self {
            global,
            overtaken: false,
            read: Mutex::default(),
            written: Mutex::default(),
            merged: Mutex::default(),
        }
    }
}

impl Default for Layers {
    fn default() -> Self {
        Self::holding(stored())
    }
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
            payload: self.global.clone(),
            version: "v1".to_string(),
            updated_at: at("2026-12-25T10:00:00Z"),
        }))
    }

    async fn replace(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
        payload: Value,
        over: Option<&str>,
        actor: &str,
    ) -> anyhow::Result<Option<ConfigSnapshot>> {
        if self.overtaken {
            return Ok(None);
        }
        self.written.lock().push((
            asked(&scope.to_string(), scope_key, &config_type.to_string()),
            payload.clone(),
            over.map(str::to_string),
            actor.to_string(),
        ));
        Ok(Some(ConfigSnapshot {
            scope: scope.clone(),
            scope_key: scope_key.to_string(),
            config_type: config_type.clone(),
            payload,
            version: "v2".to_string(),
            updated_at: at("2026-12-31T20:00:00Z"),
        }))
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

/// An edit of the global layer as `version`, when it is given.
fn global_edit(version: Option<&str>, set: Value, unset: Value) -> Option<Value> {
    Some(json!({
        "scope": "global",
        "version": version,
        "set": set,
        "unset": unset,
    }))
}

/// AEGIS ADR-073 §3e and §5b: `aegis:admin` alone changes the global layer,
/// `aegis:admin` and `aegis:operator` change a tenant's and a node's, and
/// `aegis:readonly` changes none. A layer nobody made yet is made by its first
/// edit. The store is told who writes.
#[tokio::test]
async fn only_an_admin_changes_the_global_layer_and_no_readonly_operator_changes_any() {
    let layers = Arc::new(Layers::holding(json!({ "deploy_builtins": true })));
    let base = served(Some(layers.clone())).await;
    let payload = json!({ "deploy_builtins": false });
    let set = json!([{ "path": ["deploy_builtins"], "value": false }]);
    let global = Some(json!({
        "scope": "global",
        "scope_key": "global",
        "config_type": "aegis_config",
        "version": "v1",
        "set": set,
    }));
    let tenant = Some(json!({
        "scope": "tenant",
        "scope_key": "acme",
        "version": null,
        "set": set,
    }));

    for body in [&global, &tenant] {
        let (status, _) = send(&base, &Method::PATCH, LAYERS, body, None).await;
        assert_eq!(status, 401);
        for caller in ["readonly", "consumer", "tenant", "service"] {
            let (status, answer) = send(&base, &Method::PATCH, LAYERS, body, Some(caller)).await;
            assert_eq!(status, 403, "{caller}: {answer}");
        }
    }
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &global, Some("operator")).await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["error"], "admin_required", "{answer}");
    assert!(layers.written.lock().is_empty(), "a refused caller wrote");

    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &tenant, Some("operator")).await;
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
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &global, Some("admin")).await;
    assert_eq!(status, 200, "{answer}");
    let node = Some(json!({
        "scope": "node",
        "scope_key": NODE,
        "config_type": "runtime-registry",
        "set": [{ "path": ["runtime-registry", "spec", "registry_url"], "value": "docker.io" }],
    }));
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &node, Some("admin")).await;
    assert_eq!(status, 200, "{answer}");

    let by = |role: AegisRole| operator(role).sub;
    assert_eq!(
        *layers.written.lock(),
        [
            (
                asked("tenant", "acme", "aegis-config"),
                payload.clone(),
                None,
                by(AegisRole::Operator)
            ),
            // The global layer has one key, the empty one.
            (
                asked("global", "", "aegis-config"),
                payload,
                Some("v1".to_string()),
                by(AegisRole::Admin)
            ),
            (
                asked("node", NODE, "runtime-registry"),
                json!({ "runtime-registry": { "spec": { "registry_url": "docker.io" } } }),
                None,
                by(AegisRole::Admin)
            ),
        ]
    );
}

/// An edit names the fields it changes; every other stays as it is stored.
#[tokio::test]
async fn an_edit_of_one_field_leaves_the_others_as_they_are_stored() {
    let layers = Arc::new(Layers::holding(json!({
        "runtime": { "nfs_port": 2050, "bootstrap_script": "own.py" },
        "image_tag": "0.1.0",
        "deploy_builtins": true,
    })));
    let base = served(Some(layers.clone())).await;
    let edit = global_edit(
        Some("v1"),
        json!([{ "path": ["runtime", "nfs_port"], "value": 2051 }]),
        json!([["image_tag"]]),
    );
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &edit, Some("admin")).await;
    assert_eq!(status, 200, "{answer}");
    let after = json!({
        "runtime": { "nfs_port": 2051, "bootstrap_script": "own.py" },
        "deploy_builtins": true,
    });
    assert_eq!(answer["payload"], after, "{answer}");
    assert_eq!(layers.written.lock()[0].1, after);

    // What is stored already is not stored again.
    let same = global_edit(
        Some("v1"),
        json!([{ "path": ["deploy_builtins"], "value": true }]),
        json!([]),
    );
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &same, Some("admin")).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["version"], "v1", "{answer}");
    assert_eq!(layers.written.lock().len(), 1);
}

/// An edit of a layer that somebody else changed since it was read, or made
/// meanwhile, is refused and changes nothing.
#[tokio::test]
async fn an_edit_of_an_old_version_is_refused() {
    let set = json!([{ "path": ["deploy_builtins"], "value": false }]);
    let layers = Arc::new(Layers::holding(json!({ "deploy_builtins": true })));
    let base = served(Some(layers.clone())).await;
    let gone = Some(json!({
        "scope": "tenant", "scope_key": "acme", "version": "v1", "set": set,
    }));
    for edit in [
        global_edit(Some("v0"), set.clone(), json!([])),
        global_edit(None, set.clone(), json!([])),
        gone,
    ] {
        let (status, answer) = send(&base, &Method::PATCH, LAYERS, &edit, Some("admin")).await;
        assert_eq!(status, 409, "{edit:?}: {answer}");
        assert_eq!(answer["error"], "version_changed", "{answer}");
    }
    assert!(layers.written.lock().is_empty());

    let overtaken = Arc::new(Layers {
        overtaken: true,
        ..Layers::holding(json!({ "deploy_builtins": true }))
    });
    let base = served(Some(overtaken)).await;
    let edit = global_edit(Some("v1"), set, json!([]));
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &edit, Some("admin")).await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(answer["error"], "version_changed", "{answer}");
}

/// A wrong type, or a field nobody reads, is refused with its name, and the
/// value that was sent is not repeated.
#[tokio::test]
async fn a_value_the_configuration_cannot_hold_is_refused_with_its_field() {
    let layers = Arc::new(Layers::holding(json!({ "deploy_builtins": true })));
    let base = served(Some(layers.clone())).await;
    for (path, named) in [
        (json!(["runtime", "nfs_port"]), "/runtime/nfs_port"),
        (json!(["runtime", "nfs_prt"]), "nfs_prt"),
        (json!(["llm"]), "llm"),
    ] {
        let edit = global_edit(
            Some("v1"),
            json!([{ "path": path, "value": "cornerstone" }]),
            json!([]),
        );
        let (status, answer) = send(&base, &Method::PATCH, LAYERS, &edit, Some("admin")).await;
        assert_eq!(status, 400, "{named}: {answer}");
        assert_eq!(answer["error"], "invalid_layer", "{named}: {answer}");
        let faults = answer["faults"].to_string();
        assert!(faults.contains(named), "{named}: {answer}");
        assert!(!answer.to_string().contains("cornerstone"), "{answer}");
    }
    assert!(
        layers.written.lock().is_empty(),
        "a refused layer was stored"
    );
}

/// The page's form is made from the schema an edit is checked against.
#[tokio::test]
async fn every_operator_role_reads_the_schema_and_no_one_else_does() {
    let base = served(Some(Arc::new(Layers::default()))).await;
    for role in ["admin", "operator", "readonly"] {
        let (status, body) = send(&base, &Method::GET, SCHEMA, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(body["config_type"], "aegis-config", "{role}");
        assert!(
            body["schema"]["properties"]["runtime"].is_object(),
            "{role}: {body}"
        );
    }
    let path = format!("{SCHEMA}?config_type=runtime_registry");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["schema"]["properties"]["runtime-registry"].is_object(),
        "{body}"
    );
    for caller in ["consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::GET, SCHEMA, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
    }
    let (status, _) = send(&base, &Method::GET, SCHEMA, &None, None).await;
    assert_eq!(status, 401);
    let path = format!("{SCHEMA}?config_type=node-config");
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 400);
}

/// On PostgreSQL: of two edits over one version one is stored, a first layer
/// is made once, and each change that is stored has its audit row, which holds
/// no value.
#[tokio::test]
async fn of_two_edits_over_one_version_one_is_stored() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let base = serve(
        admin_config_router(AdminConfigState {
            layers: Some(
                Arc::new(PgConfigLayerRepository::new(Arc::new(db.pool.clone())))
                    as Arc<dyn ConfigLayerStore>,
            ),
        }),
        Some(identity_provider(&[(
            "admin",
            operator(AegisRole::Admin),
            "",
        )])),
        None,
    )
    .await;
    let edit = |version: Option<&str>, field: &str, value: Value| {
        Some(json!({
            "scope": "node",
            "scope_key": NODE,
            "version": version,
            "set": [{ "path": ["runtime", field], "value": value }],
        }))
    };
    let one_wins = |first: (u16, Value), second: (u16, Value)| {
        let mut statuses = [first.0, second.0];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409], "{} {}", first.1, second.1);
        if first.0 == 200 {
            first.1
        } else {
            second.1
        }
    };

    let port = edit(None, "nfs_port", json!(2050));
    let script = edit(None, "bootstrap_script", json!("own.py"));
    let (first, second) = tokio::join!(
        send(&base, &Method::PATCH, LAYERS, &port, Some("admin")),
        send(&base, &Method::PATCH, LAYERS, &script, Some("admin")),
    );
    let made = one_wins(first, second);

    let version = made["version"].as_str();
    let port = edit(version, "nfs_port", json!(2051));
    let script = edit(version, "bootstrap_script", json!("other.py"));
    let (first, second) = tokio::join!(
        send(&base, &Method::PATCH, LAYERS, &port, Some("admin")),
        send(&base, &Method::PATCH, LAYERS, &script, Some("admin")),
    );
    let changed = one_wins(first, second);

    let path = format!("{LAYERS}?scope=node&scope_key={NODE}");
    let (_, held) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(held[0]["payload"], changed["payload"], "{held}");
    assert_eq!(held[0]["version"], changed["version"], "{held}");

    let rows: Vec<(String, Option<Value>, Option<Value>)> = sqlx::query_as(
        "SELECT actor_id, before_state, after_state FROM admin_audit_log \
         WHERE target_resource LIKE 'config_layer:%' ORDER BY created_at, id",
    )
    .fetch_all(&db.pool)
    .await
    .expect("read the audit log");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, operator(AegisRole::Admin).sub);
    assert_eq!(rows[0].1, None);
    assert_eq!(rows[1].1, Some(json!({ "version": made["version"] })));
    assert!(!format!("{rows:?}").contains(".py"), "{rows:?}");
    db.remove().await;
}

/// A request that names no layer, or a layer no node would read, is refused
/// and reaches no store.
#[tokio::test]
async fn a_request_the_routes_cannot_serve_as_asked_is_refused() {
    let layers = Arc::new(Layers::default());
    let base = served(Some(layers.clone())).await;
    let set = json!([{ "path": ["deploy_builtins"], "value": false }]);
    for body in [
        json!({ "scope": "cluster", "scope_key": "acme", "set": set }),
        json!({ "scope": "tenant", "set": set }),
        json!({ "scope": "tenant", "scope_key": "", "set": set }),
        json!({ "scope": "tenant", "scope_key": "Not A Tenant", "set": set }),
        json!({ "scope": "node", "scope_key": "worker-7", "set": set }),
        json!({ "scope": "global", "scope_key": "acme", "set": set }),
        json!({ "scope": "tenant", "scope_key": "acme" }),
        json!({ "scope": "tenant", "scope_key": "acme", "set": { "deploy_builtins": false } }),
        json!({ "scope": "tenant", "scope_key": "acme", "set": [{ "path": ["deploy_builtins"] }] }),
        json!({
            "scope": "tenant",
            "scope_key": "acme",
            "config_type": "node-config",
            "set": set,
        }),
        json!({ "scope": "tenant", "scope_key": "acme", "set": set, "force": true }),
        // A layer is not sent whole.
        json!({ "scope": "tenant", "scope_key": "acme", "payload": { "deploy_builtins": false } }),
    ] {
        let (status, answer) = send(
            &base,
            &Method::PATCH,
            LAYERS,
            &Some(body.clone()),
            Some("admin"),
        )
        .await;
        assert_eq!(status, 400, "{body}: {answer}");
    }
    assert!(
        layers.read.lock().is_empty(),
        "a refused request read a layer"
    );
    // A layer whose security contexts no node could read (zaru ITEM-2125).
    let unreadable = Some(json!({
        "scope": "tenant",
        "scope_key": "acme",
        "set": [{
            "path": ["security_contexts"],
            "value": [{ "name": "npm-only", "denylist": ["cmd.run"] }],
        }],
    }));
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &unreadable, Some("admin")).await;
    assert_eq!(status, 400, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("npm-only"),
        "{answer}"
    );
    // Every node of a database shares one set of security contexts.
    let for_one_node = Some(json!({
        "scope": "node",
        "scope_key": "7b0c6f0e-3c0c-4f43-9a51-0f4a0d1f7a11",
        "set": [{ "path": ["security_contexts"], "value": [{ "name": "npm-only" }] }],
    }));
    let (status, answer) = send(&base, &Method::PATCH, LAYERS, &for_one_node, Some("admin")).await;
    assert_eq!(status, 400, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("global layer"),
        "{answer}"
    );
    assert!(
        layers.written.lock().is_empty(),
        "a refused layer was stored"
    );

    let read = layers.read.lock().len();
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
    assert_eq!(
        layers.read.lock().len(),
        read,
        "a refused request read a layer"
    );
}

#[tokio::test]
async fn a_layer_is_read_and_edited_only_and_a_node_without_a_database_says_so() {
    let base = served(Some(Arc::new(Layers::default()))).await;
    for method in [Method::POST, Method::PUT, Method::DELETE] {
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
        "set": [{ "path": ["deploy_builtins"], "value": false }],
    }));
    let (status, _) = send(&base, &Method::PATCH, LAYERS, &tenant, Some("admin")).await;
    assert_eq!(status, 503);
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("consumer")).await;
    assert_eq!(status, 403, "the role is checked first");
}
