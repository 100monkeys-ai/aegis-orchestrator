// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/tenants` and `GET /v1/admin/tenants/{slug}` (AEGIS ADR-073
//! §6, clause 13; ADR-056): the tenants, for operators to read.
//!
//! - `GET /v1/admin/tenants?limit=&offset=` answers a JSON array of the
//!   tenants that are not deleted, in the order of their slugs: `slug`,
//!   `display_name`, `status`, `kind`, `created_at`, `updated_at`. `limit` is
//!   [`DEFAULT_LIMIT`] unless given and at most [`MAX_LIMIT`]; `offset` is at
//!   most [`MAX_OFFSET`].
//! - `GET /v1/admin/tenants/{slug}` answers one tenant so, with the `tier` it
//!   is held to now and that tier's limits: `max_concurrent_executions`,
//!   `max_agents`, `max_storage_gb`, each `null` for the platform's own
//!   tenants, which have none. 404 for a tenant that is unknown or deleted.
//! - A tier is read, never stored here: it comes from what is paid and what
//!   an operator gave (`/v1/admin/tenants/{slug}/plan`, `handlers::team_plans`),
//!   and the limits follow from the tier. A tier that cannot be read answers
//!   500 and no guess.
//! - Every operator role reads (ADR-073 §3e); a caller of any other kind is
//!   refused 403, one with no identity 401. The tenants span the platform.
//! - No answer holds a tenant's realm or its namespace in the vault.
//! - Both routes only read.

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::application::person_tier::PersonTiers;
use aegis_orchestrator_core::application::tenant_quota::quota_tier;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::TenantRepository;
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantQuotas, TenantTier};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository;
use aegis_orchestrator_core::infrastructure::repositories::BillingRepository;

use crate::daemon::state::AppState;

const DEFAULT_LIMIT: usize = 200;
/// The most tenants one request answers.
const MAX_LIMIT: usize = 1_000;
/// The furthest a request may begin.
const MAX_OFFSET: usize = 100_000;

/// What the routes ask of the tenants' store.
#[async_trait::async_trait]
pub(crate) trait TenantRegistry: Send + Sync {
    /// The tenants that are not deleted, in the order of their slugs:
    /// `limit` of them from `offset` on.
    async fn page(&self, limit: usize, offset: usize) -> anyhow::Result<Vec<Tenant>>;
    /// The tenant, unless it is unknown or deleted.
    async fn one(&self, tenant: &TenantId) -> anyhow::Result<Option<Tenant>>;
    /// The tier the tenant is held to now. An error when any part of it
    /// cannot be read.
    async fn tier(&self, tenant: &TenantId) -> anyhow::Result<TenantTier>;
}

/// The tenants in the daemon's Postgres, and the tier each is held to as the
/// quota checks read it.
pub(crate) struct PgTenantRegistry {
    pub(crate) tenants: PostgresTenantRepository,
    pub(crate) billing: Arc<dyn BillingRepository>,
    pub(crate) person_tiers: Arc<dyn PersonTiers>,
}

#[async_trait::async_trait]
impl TenantRegistry for PgTenantRegistry {
    async fn page(&self, limit: usize, offset: usize) -> anyhow::Result<Vec<Tenant>> {
        let limit = i64::try_from(limit)?;
        let offset = i64::try_from(offset)?;
        Ok(self.tenants.list_not_deleted(limit, offset).await?)
    }

    async fn one(&self, tenant: &TenantId) -> anyhow::Result<Option<Tenant>> {
        Ok(self.tenants.find_by_slug(tenant).await?)
    }

    async fn tier(&self, tenant: &TenantId) -> anyhow::Result<TenantTier> {
        Ok(quota_tier(self.person_tiers.as_ref(), self.billing.as_ref(), tenant).await?)
    }
}

#[derive(Clone)]
pub(crate) struct AdminTenantsState {
    /// `None` when the node has no Postgres pool; both routes then answer
    /// 503 to an authorised caller.
    pub(crate) tenants: Option<Arc<dyn TenantRegistry>>,
}

/// The routes over the daemon's own stores.
pub(crate) fn routes(state: &AppState) -> Router {
    let tenants = match (&state.db_pool, &state.billing_repo, &state.person_tiers) {
        (Some(pool), Some(billing), Some(person_tiers)) => Some(Arc::new(PgTenantRegistry {
            tenants: PostgresTenantRepository::new(pool.clone()),
            billing: billing.clone(),
            person_tiers: person_tiers.clone(),
        }) as Arc<dyn TenantRegistry>),
        _ => None,
    };
    admin_tenants_router(AdminTenantsState { tenants })
}

pub(crate) fn admin_tenants_router(state: AdminTenantsState) -> Router {
    Router::new()
        .route("/v1/admin/tenants", get(list_tenants_handler))
        .route("/v1/admin/tenants/{slug}", get(read_tenant_handler))
        .with_state(state)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListParams {
    limit: Option<usize>,
    offset: Option<usize>,
}

fn refusal(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({ "error": error, "message": message }))).into_response()
}

fn bad_request(message: String) -> Response {
    refusal(StatusCode::BAD_REQUEST, "bad_request", &message)
}

fn no_database() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "This node keeps no tenants: it has no database"})),
    )
        .into_response()
}

fn store_failed(what: &str, error: anyhow::Error) -> Response {
    tracing::error!(error = %error, what, "Reading the tenants failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": what })),
    )
        .into_response()
}

fn no_store(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// Whether the request comes from an operator, or its refusal.
#[allow(clippy::result_large_err)]
fn operator_only(identity: Option<&UserIdentity>) -> Result<(), Response> {
    let Some(identity) = identity else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response());
    };
    match &identity.identity_kind {
        IdentityKind::Operator { .. } => Ok(()),
        _ => Err(refusal(
            StatusCode::FORBIDDEN,
            "operator_required",
            "The tenants span the platform and are restricted to operators.",
        )),
    }
}

/// A tenant as every operator role is shown it: neither its realm nor its
/// namespace in the vault.
fn shown(tenant: &Tenant) -> Value {
    json!({
        "slug": tenant.slug.as_str(),
        "display_name": tenant.display_name,
        "status": tenant.status,
        "kind": tenant.kind().as_str(),
        "created_at": tenant.created_at,
        "updated_at": tenant.updated_at,
    })
}

/// The limits of `tier`, by the names of [`TenantQuotas`]: `null` for the
/// platform's own tier, which has none.
fn limits_of(tier: &TenantTier) -> [(&'static str, Value); 3] {
    let limits = match tier {
        TenantTier::System => [Value::Null, Value::Null, Value::Null],
        tier => {
            let quotas = TenantQuotas::for_tier(tier);
            [
                json!(quotas.max_concurrent_executions),
                json!(quotas.max_agents),
                json!(quotas.max_storage_gb),
            ]
        }
    };
    let [executions, agents, storage] = limits;
    [
        ("max_concurrent_executions", executions),
        ("max_agents", agents),
        ("max_storage_gb", storage),
    ]
}

pub(crate) async fn list_tenants_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    if let Err(refusal) = operator_only(identity.as_ref().map(|Extension(id)| id)) {
        return refusal;
    }
    let params = match params {
        Ok(Query(params)) => params,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return bad_request(format!("limit must be from 1 to {MAX_LIMIT}"));
    }
    let offset = params.offset.unwrap_or(0);
    if offset > MAX_OFFSET {
        return bad_request(format!("offset must be at most {MAX_OFFSET}"));
    }
    let Some(tenants) = &state.tenants else {
        return no_database();
    };
    match tenants.page(limit, offset).await {
        Ok(page) => no_store(Value::Array(page.iter().map(shown).collect())),
        Err(e) => store_failed("The tenants could not be read.", e),
    }
}

pub(crate) async fn read_tenant_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
) -> Response {
    if let Err(refusal) = operator_only(identity.as_ref().map(|Extension(id)| id)) {
        return refusal;
    }
    let Ok(slug) = TenantId::new(slug) else {
        return bad_request("slug must be a tenant's id".to_string());
    };
    let Some(tenants) = &state.tenants else {
        return no_database();
    };
    let tenant = match tenants.one(&slug).await {
        Ok(Some(tenant)) => tenant,
        Ok(None) => return refusal(StatusCode::NOT_FOUND, "not_found", "There is no such tenant."),
        Err(e) => return store_failed("The tenant could not be read.", e),
    };
    let tier = match tenants.tier(&slug).await {
        Ok(tier) => tier,
        Err(e) => return store_failed("The tenant's plan could not be read.", e),
    };
    let mut body = shown(&tenant);
    body["tier"] = json!(tier.as_keycloak_str());
    for (name, limit) in limits_of(&tier) {
        body[name] = limit;
    }
    no_store(body)
}
