// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/config/*` (AEGIS ADR-073 §5, clauses 7 and 13; ADR-060): the
//! configuration layers, for the operators' page at `/admin/config`.
//!
//! - `GET /v1/admin/config/layers?scope=&scope_key=&config_type=` answers a
//!   JSON array holding the one layer named, or nothing when none is stored.
//!   `scope` is `global`, `tenant` or `node`; `scope_key` (or `target_id`)
//!   is the tenant's id or the node's id and is left out for `global`;
//!   `config_type` is `aegis_config` (when left out) or `runtime_registry`.
//! - `PATCH /v1/admin/config/layers`
//!   `{scope, scope_key, config_type, version, set, unset}` changes some
//!   fields of the layer and answers it. `version` is the one the edit was
//!   made on, left out for a layer nobody made yet; when it is not the one
//!   stored now the edit is refused 409 `version_changed`, so no edit undoes
//!   another. `set` is a list of `{path, value}`, `unset` a list of paths,
//!   and a path is the list of names that lead to a field. The store writes
//!   the change's `admin_audit_log` row in the same transaction.
//! - The layer as it would be stored is checked against the schema of its
//!   type (`domain::config_layer`). One that does not fit is refused 400
//!   `invalid_layer`, with each place in `faults` and no value repeated.
//! - `GET /v1/admin/config/schema?config_type=` answers that schema,
//!   `{config_type, schema}`.
//! - `GET /v1/admin/config/effective?node_id=&tenant_id=&config_type=`
//!   answers `{payload, version}`: global, then the tenant's layer when one
//!   is named, then the node's.
//! - Every operator role reads (ADR-073 §3e); a caller of any other kind is
//!   refused 403, one with no identity 401. `aegis:admin` and
//!   `aegis:operator` change a tenant's and a node's layer, `aegis:admin`
//!   alone the global one (§5b), `aegis:readonly` none.
//! - A layer is free JSON and may hold a credential. `aegis:admin` and
//!   `aegis:operator` are answered what is stored, because they store it
//!   back. `aegis:readonly` is answered it through [`without_secrets`].
//! - A parameter or field the routes do not know is refused 400, and so is a
//!   node's layer that sets `security_contexts`: all nodes share one set.

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::cluster::{
    ConfigLayerRepository, ConfigScope, ConfigSnapshot, ConfigType, MergedConfig, NodeId,
};
use aegis_orchestrator_core::domain::config_layer::{self, FieldChange, LayerChange};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::node_config::{
    check_node_layer_sets_no_contexts, check_stored_security_contexts,
};
use aegis_orchestrator_core::domain::secrets::{redact_url, secret_reference};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::infrastructure::cluster::PgConfigLayerRepository;

/// What the routes ask of the layers' store.
#[async_trait::async_trait]
pub(crate) trait ConfigLayerStore: Send + Sync {
    /// The layer named, when one is stored.
    async fn layer(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
    ) -> anyhow::Result<Option<ConfigSnapshot>>;
    /// Store the layer for `actor` in the place of its version `over`, or as
    /// the first when `over` is `None`, with the change's `admin_audit_log`
    /// row (AEGIS ADR-073, clause 10). `None`, and nothing stored, when that
    /// is not the version held.
    async fn replace(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
        payload: Value,
        over: Option<&str>,
        actor: &str,
    ) -> anyhow::Result<Option<ConfigSnapshot>>;
    /// The configuration `node` runs: global, then `tenant`'s, then its own.
    async fn effective(
        &self,
        node: &NodeId,
        tenant: Option<&str>,
        config_type: &ConfigType,
    ) -> anyhow::Result<MergedConfig>;
}

#[async_trait::async_trait]
impl ConfigLayerStore for PgConfigLayerRepository {
    async fn layer(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
    ) -> anyhow::Result<Option<ConfigSnapshot>> {
        self.get_layer(scope, scope_key, config_type).await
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
        self.replace_layer_as(scope, scope_key, config_type, payload, over, actor)
            .await
    }

    async fn effective(
        &self,
        node: &NodeId,
        tenant: Option<&str>,
        config_type: &ConfigType,
    ) -> anyhow::Result<MergedConfig> {
        self.get_merged_config(node, tenant, config_type).await
    }
}

#[derive(Clone)]
pub(crate) struct AdminConfigState {
    /// `None` when the node has no Postgres pool; every route then answers
    /// 503 to an authorised caller.
    pub(crate) layers: Option<Arc<dyn ConfigLayerStore>>,
}

pub(crate) fn admin_config_router(state: AdminConfigState) -> Router {
    Router::new()
        .route(
            "/v1/admin/config/layers",
            get(read_layer_handler).patch(edit_layer_handler),
        )
        .route("/v1/admin/config/schema", get(read_schema_handler))
        .route("/v1/admin/config/effective", get(read_effective_handler))
        .with_state(state)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LayerParams {
    scope: Option<String>,
    #[serde(alias = "target_id")]
    scope_key: Option<String>,
    config_type: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LayerEdit {
    scope: String,
    scope_key: Option<String>,
    config_type: Option<String>,
    version: Option<String>,
    #[serde(default)]
    set: Vec<FieldChange>,
    #[serde(default)]
    unset: Vec<Vec<String>>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SchemaParams {
    config_type: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EffectiveParams {
    node_id: Option<String>,
    tenant_id: Option<String>,
    config_type: Option<String>,
}

fn refusal(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({ "error": error, "message": message }))).into_response()
}

fn bad_request(message: String) -> Response {
    refusal(StatusCode::BAD_REQUEST, "bad_request", &message)
}

fn version_changed() -> Response {
    refusal(
        StatusCode::CONFLICT,
        "version_changed",
        "The layer was changed since it was read, and nothing of this edit was stored. Read the layer again and make the edit on it.",
    )
}

/// The refusal of a layer that does not fit its schema.
fn invalid_layer(faults: Vec<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": "invalid_layer",
            "message": format!(
                "The configuration cannot hold this layer: {}",
                faults.join("; ")
            ),
            "faults": faults,
        })),
    )
        .into_response()
}

fn no_database() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "This node keeps no configuration layers: it has no database"})),
    )
        .into_response()
}

fn store_failed(what: &str, error: anyhow::Error) -> Response {
    tracing::error!(error = %error, what, "A configuration layer request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": what })),
    )
        .into_response()
}

fn no_store(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// The operator a request comes from and their role, or its refusal.
#[allow(clippy::result_large_err)]
fn operator_of(identity: Option<&UserIdentity>) -> Result<(&UserIdentity, &AegisRole), Response> {
    let Some(identity) = identity else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response());
    };
    match &identity.identity_kind {
        IdentityKind::Operator { aegis_role } => Ok((identity, aegis_role)),
        _ => Err(refusal(
            StatusCode::FORBIDDEN,
            "operator_required",
            "The configuration layers span every tenant and node and are restricted to operators.",
        )),
    }
}

/// One layer, named as the store keeps it.
struct Place {
    scope: ConfigScope,
    scope_key: String,
    config_type: ConfigType,
}

fn config_type_of(text: Option<&str>) -> Result<ConfigType, String> {
    match text {
        None | Some("aegis_config" | "aegis-config") => Ok(ConfigType::AegisConfig),
        Some("runtime_registry" | "runtime-registry") => Ok(ConfigType::RuntimeRegistry),
        Some(_) => Err("config_type must be aegis_config or runtime_registry".to_string()),
    }
}

/// The layer a request names, or what is wrong with the name. The global
/// layer has one key, the empty one, which the merge reads; a tenant's key is
/// its id and a node's its id, as the merge reads them.
fn place_of(
    scope: Option<&str>,
    scope_key: Option<&str>,
    config_type: Option<&str>,
) -> Result<Place, String> {
    let config_type = config_type_of(config_type)?;
    let (scope, scope_key) = match (scope, scope_key) {
        (Some("global"), None | Some("" | "global")) => (ConfigScope::Global, String::new()),
        (Some("global"), Some(_)) => return Err("the global layer has no scope_key".to_string()),
        (Some("tenant"), Some(key)) => match TenantId::from_string(key) {
            Ok(tenant) => (ConfigScope::Tenant, tenant.as_str().to_string()),
            Err(_) => return Err("scope_key must be a tenant's id".to_string()),
        },
        (Some("node"), Some(key)) => match NodeId::from_string(key) {
            Ok(node) => (ConfigScope::Node, node.to_string()),
            Err(_) => return Err("scope_key must be a node's id, a UUID".to_string()),
        },
        (Some("tenant" | "node"), None) => {
            return Err("scope_key is required for a tenant's or a node's layer".to_string())
        }
        _ => return Err("scope must be global, tenant or node".to_string()),
    };
    Ok(Place {
        scope,
        scope_key,
        config_type,
    })
}

const HIDDEN: &str = "[REDACTED]";

/// A field's name says it holds a secret when one of its words is one of
/// these.
const SECRET_WORDS: &[&str] = &[
    "key",
    "keys",
    "token",
    "secret",
    "secrets",
    "password",
    "passwd",
    "credential",
    "credentials",
    "authorization",
    "signature",
    "dsn",
];

/// Or when it contains one of these, however it is spelled.
const SECRET_PARTS: &[&str] = &[
    "secret",
    "password",
    "passwd",
    "credential",
    "apikey",
    "privatekey",
    "accesstoken",
];

fn names_a_secret(field: &str) -> bool {
    let field = field.to_ascii_lowercase();
    field
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| SECRET_WORDS.contains(&word))
        || SECRET_PARTS.iter().any(|part| field.contains(part))
}

/// A layer as a role that only reads is shown it (AEGIS ADR-150 V8: a
/// secret's path is listed to `aegis:admin` and `aegis:operator` only).
///
/// - A reference to a secret (`secret:...`, `env:...`) is hidden, so its path
///   is not shown.
/// - Every text and number beneath a field whose name says it holds a secret
///   ([`names_a_secret`]) is hidden.
/// - An address is shown without its user info and its secret parameters.
///
/// A field is known by its name alone, so a literal secret in a field of any
/// other name is shown as it is stored.
pub(crate) fn without_secrets(value: Value, beneath_a_secret: bool) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(name, value)| {
                    let hide = beneath_a_secret || names_a_secret(&name);
                    (name, without_secrets(value, hide))
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| without_secrets(item, beneath_a_secret))
                .collect(),
        ),
        Value::String(_) | Value::Number(_) if beneath_a_secret => Value::String(HIDDEN.into()),
        Value::String(text) if secret_reference(&text).is_some() => Value::String(HIDDEN.into()),
        Value::String(text) if text.contains("://") => Value::String(redact_url(&text)),
        other => other,
    }
}

fn payload_for(role: &AegisRole, payload: Value) -> Value {
    if role.changes_scope() {
        payload
    } else {
        without_secrets(payload, false)
    }
}

fn shown(role: &AegisRole, layer: ConfigSnapshot) -> Value {
    let ConfigSnapshot {
        scope,
        scope_key,
        config_type,
        payload,
        version,
        updated_at,
    } = layer;
    json!({
        "scope": scope.to_string(),
        "scope_key": scope_key,
        "config_type": config_type.to_string(),
        "payload": payload_for(role, payload),
        "version": version,
        "updated_at": updated_at,
    })
}

pub(crate) async fn read_layer_handler(
    State(state): State<AdminConfigState>,
    identity: Option<Extension<UserIdentity>>,
    params: Result<Query<LayerParams>, QueryRejection>,
) -> Response {
    let (_, role) = match operator_of(identity.as_ref().map(|Extension(id)| id)) {
        Ok(operator) => operator,
        Err(refusal) => return refusal,
    };
    let place = match params {
        Ok(Query(params)) => place_of(
            params.scope.as_deref(),
            params.scope_key.as_deref(),
            params.config_type.as_deref(),
        ),
        Err(rejection) => Err(rejection.body_text()),
    };
    let place = match place {
        Ok(place) => place,
        Err(message) => return bad_request(message),
    };
    let Some(layers) = &state.layers else {
        return no_database();
    };
    match layers
        .layer(&place.scope, &place.scope_key, &place.config_type)
        .await
    {
        Ok(layer) => no_store(Value::Array(
            layer.into_iter().map(|layer| shown(role, layer)).collect(),
        )),
        Err(e) => store_failed("The configuration layer could not be read.", e),
    }
}

pub(crate) async fn read_schema_handler(
    identity: Option<Extension<UserIdentity>>,
    params: Result<Query<SchemaParams>, QueryRejection>,
) -> Response {
    if let Err(refusal) = operator_of(identity.as_ref().map(|Extension(id)| id)) {
        return refusal;
    }
    let config_type = match params {
        Ok(Query(params)) => config_type_of(params.config_type.as_deref()),
        Err(rejection) => Err(rejection.body_text()),
    };
    match config_type {
        Ok(config_type) => no_store(json!({
            "config_type": config_type.to_string(),
            "schema": config_layer::schema(&config_type),
        })),
        Err(message) => bad_request(message),
    }
}

pub(crate) async fn edit_layer_handler(
    State(state): State<AdminConfigState>,
    identity: Option<Extension<UserIdentity>>,
    body: Result<Json<LayerEdit>, JsonRejection>,
) -> Response {
    let (operator, role) = match operator_of(identity.as_ref().map(|Extension(id)| id)) {
        Ok(operator) => operator,
        Err(refusal) => return refusal,
    };
    if !role.changes_scope() {
        return refusal(
            StatusCode::FORBIDDEN,
            "write_role_required",
            "aegis:readonly changes no configuration layer.",
        );
    }
    let Json(edit) = match body {
        Ok(body) => body,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let place = match place_of(
        Some(&edit.scope),
        edit.scope_key.as_deref(),
        edit.config_type.as_deref(),
    ) {
        Ok(place) => place,
        Err(message) => return bad_request(message),
    };
    if place.scope == ConfigScope::Global && !matches!(role, AegisRole::Admin) {
        return refusal(
            StatusCode::FORBIDDEN,
            "admin_required",
            "Only aegis:admin changes the global layer.",
        );
    }
    let change = LayerChange {
        set: edit.set,
        unset: edit.unset,
    };
    if change.is_empty() {
        return bad_request("set or unset must name a field to change".to_string());
    }
    let Some(layers) = &state.layers else {
        return no_database();
    };
    let held = match layers
        .layer(&place.scope, &place.scope_key, &place.config_type)
        .await
    {
        Ok(held) => held,
        Err(e) => return store_failed("The configuration layer could not be read.", e),
    };
    if held.as_ref().map(|layer| &layer.version) != edit.version.as_ref() {
        return version_changed();
    }
    let none = json!({});
    let before = held.as_ref().map_or(&none, |layer| &layer.payload);
    let payload = match change.applied_to(before) {
        Ok(payload) => payload,
        Err(message) => return bad_request(message),
    };
    // A node would refuse every call under a security context it cannot read.
    let contexts = match (&place.config_type, &place.scope) {
        (ConfigType::RuntimeRegistry, _) => Ok(()),
        (ConfigType::AegisConfig, ConfigScope::Node) => check_stored_security_contexts(&payload)
            .and_then(|()| check_node_layer_sets_no_contexts(&payload)),
        (ConfigType::AegisConfig, _) => check_stored_security_contexts(&payload),
    };
    if let Err(e) = contexts {
        return bad_request(e.to_string());
    }
    if let Err(faults) = config_layer::check(&place.config_type, &payload) {
        return invalid_layer(faults);
    }
    if payload == *before {
        return match held {
            Some(layer) => no_store(shown(role, layer)),
            None => bad_request("a first layer must set a field".to_string()),
        };
    }
    match layers
        .replace(
            &place.scope,
            &place.scope_key,
            &place.config_type,
            payload,
            edit.version.as_deref(),
            &operator.sub,
        )
        .await
    {
        Ok(Some(layer)) => no_store(shown(role, layer)),
        Ok(None) => version_changed(),
        Err(e) => store_failed("The configuration layer could not be stored.", e),
    }
}

/// The node, the tenant and the kind a merged configuration is asked for.
fn effective_of(params: EffectiveParams) -> Result<(NodeId, Option<String>, ConfigType), String> {
    let config_type = config_type_of(params.config_type.as_deref())?;
    let node = params
        .node_id
        .as_deref()
        .and_then(|id| NodeId::from_string(id).ok())
        .ok_or_else(|| "node_id must be a node's id, a UUID".to_string())?;
    let tenant = match params.tenant_id {
        None => None,
        Some(id) => match TenantId::from_string(&id) {
            Ok(tenant) => Some(tenant.as_str().to_string()),
            Err(_) => return Err("tenant_id must be a tenant's id".to_string()),
        },
    };
    Ok((node, tenant, config_type))
}

pub(crate) async fn read_effective_handler(
    State(state): State<AdminConfigState>,
    identity: Option<Extension<UserIdentity>>,
    params: Result<Query<EffectiveParams>, QueryRejection>,
) -> Response {
    let (_, role) = match operator_of(identity.as_ref().map(|Extension(id)| id)) {
        Ok(operator) => operator,
        Err(refusal) => return refusal,
    };
    let asked = match params {
        Ok(Query(params)) => effective_of(params),
        Err(rejection) => Err(rejection.body_text()),
    };
    let (node, tenant, config_type) = match asked {
        Ok(asked) => asked,
        Err(message) => return bad_request(message),
    };
    let Some(layers) = &state.layers else {
        return no_database();
    };
    match layers
        .effective(&node, tenant.as_deref(), &config_type)
        .await
    {
        Ok(merged) => no_store(json!({
            "payload": payload_for(role, merged.payload),
            "version": merged.version,
        })),
        Err(e) => store_failed("The merged configuration could not be read.", e),
    }
}
