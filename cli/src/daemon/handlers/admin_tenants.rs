// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/tenants` (AEGIS ADR-073 §6, clause 13; ADR-056): the tenants,
//! for operators to read, to suspend and to open again.
//!
//! - `GET /v1/admin/tenants?limit=&offset=` answers a JSON array of the
//!   tenants that are not deleted, in the order of their slugs: `slug`,
//!   `display_name`, `status`, `kind`, `created_at`, `updated_at`, and the
//!   `tier` and the use [`super::admin_tenant_use`] reads. `limit` is
//!   [`DEFAULT_LIMIT`] unless given and at most [`MAX_LIMIT`]; `offset` is at
//!   most [`MAX_OFFSET`].
//! - `GET /v1/admin/tenants/{slug}` answers one tenant so, with its
//!   `model_use` and the limits of its tier: `max_concurrent_executions`,
//!   `max_agents`, `max_storage_gb`, each `null` for the platform's own
//!   tenants, which have none. 404 for a tenant that is unknown or deleted.
//! - `GET /v1/admin/tenants/{slug}/storage`, `/users`, `/agents` and
//!   `/executions` are [`super::admin_tenant_use`]'s.
//! - A tier is read, never stored here: it comes from what is paid and what
//!   an operator gave (`/v1/admin/tenants/{slug}/plan`, `handlers::team_plans`),
//!   and the limits follow from the tier. One tenant whose tier cannot be
//!   read answers 500 and no guess; the list then answers each `tier` `null`.
//! - `POST /v1/admin/tenants/{slug}/suspend` `{reason}` closes the tenant:
//!   nothing acts in it over REST, gRPC or SEAL, nothing starts in it, and
//!   every unfinished run of it is ended ([`super::admin_tenant_work`]).
//!   Answers `slug`, `status`, `changed` and `runs_ended`; 500 `runs_left`
//!   with their number when some could not be ended. Suspending a suspended
//!   tenant changes nothing and tries its runs again.
//! - `POST /v1/admin/tenants/{slug}/resume` opens it again. Ended runs stay
//!   ended. A team that nobody pays for stays closed all the same: that is
//!   `teams.status`, which follows its plan.
//! - The platform's own tenants are neither suspended nor resumed: 409.
//! - Every operator role reads (ADR-073 §3e); suspending and resuming take
//!   the Operator or Admin role. A caller of any other kind is refused 403,
//!   one with no identity 401. The tenants span the platform.
//! - Each change leaves its `admin_audit_log` row in its own transaction.
//! - No answer holds a tenant's realm or its namespace in the vault.

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::application::person_tier::PersonTiers;
use aegis_orchestrator_core::application::tenant_quota::quota_tier;
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::TenantRepository;
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantQuotas, TenantTier};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::{
    PostgresTenantRepository, SuspensionChange,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant_use::PostgresTenantUse;
use aegis_orchestrator_core::infrastructure::repositories::BillingRepository;

use super::admin_tenant_use::{
    model_use_of, tenant_agents_handler, tenant_executions_handler, tenant_storage_handler,
    tenant_users_handler, tiers_of, CountedUse, DaemonTenantUse, TenantUse,
};
use super::admin_tenant_work::{end_all, DaemonTenantWork, TenantWork};
use crate::daemon::fault_answer::for_people;
use crate::daemon::state::AppState;

const DEFAULT_LIMIT: usize = 200;
/// The most tenants one request answers.
const MAX_LIMIT: usize = 1_000;
/// The furthest a request may begin.
const MAX_OFFSET: usize = 100_000;
/// The longest reason of a suspension, in characters.
const MAX_REASON: usize = 1_000;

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
    /// Suspend the tenant for `reason`, or open it again when there is none,
    /// with the audit row of the operator `by` in the same transaction.
    async fn set_suspended(
        &self,
        tenant: &TenantId,
        by: &str,
        reason: Option<&str>,
    ) -> anyhow::Result<SuspensionChange>;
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

    async fn set_suspended(
        &self,
        tenant: &TenantId,
        by: &str,
        reason: Option<&str>,
    ) -> anyhow::Result<SuspensionChange> {
        Ok(self.tenants.set_suspended(tenant, by, reason).await?)
    }
}

#[derive(Clone)]
pub(crate) struct AdminTenantsState {
    /// `None` when the node has no Postgres pool; every route then answers
    /// 503 to an authorised caller.
    pub(crate) tenants: Option<Arc<dyn TenantRegistry>>,
    /// What the tenants use; `None` as `tenants` is.
    pub(crate) uses: Option<Arc<dyn TenantUse>>,
    /// What a suspension ends.
    pub(crate) work: Arc<dyn TenantWork>,
}

/// The routes over the daemon's own stores.
pub(crate) fn routes(state: &AppState) -> Router {
    let tenants = match (&state.db_pool, &state.billing_repo, &state.person_tiers) {
        (Some(pool), Some(billing), Some(person_tiers)) => Some(Arc::new(PgTenantRegistry {
            tenants: PostgresTenantRepository::new(pool.clone()),
            billing: billing.clone(),
            person_tiers: person_tiers.clone(),
        })
            as Arc<dyn TenantRegistry>),
        _ => None,
    };
    let uses = state.db_pool.as_ref().map(|pool| {
        Arc::new(DaemonTenantUse {
            stored: PostgresTenantUse::new(pool.clone()),
            volumes: state.user_volume_service.volume_service.clone(),
            keycloak: state.keycloak_admin.clone(),
        }) as Arc<dyn TenantUse>
    });
    let work = Arc::new(DaemonTenantWork {
        state: state.clone(),
    });
    admin_tenants_router(AdminTenantsState {
        tenants,
        uses,
        work,
    })
}

pub(crate) fn admin_tenants_router(state: AdminTenantsState) -> Router {
    Router::new()
        .route("/v1/admin/tenants", get(list_tenants_handler))
        .route("/v1/admin/tenants/{slug}", get(read_tenant_handler))
        .route(
            "/v1/admin/tenants/{slug}/storage",
            get(tenant_storage_handler),
        )
        .route("/v1/admin/tenants/{slug}/users", get(tenant_users_handler))
        .route(
            "/v1/admin/tenants/{slug}/agents",
            get(tenant_agents_handler),
        )
        .route(
            "/v1/admin/tenants/{slug}/executions",
            get(tenant_executions_handler),
        )
        .route(
            "/v1/admin/tenants/{slug}/suspend",
            post(suspend_tenant_handler),
        )
        .route(
            "/v1/admin/tenants/{slug}/resume",
            post(resume_tenant_handler),
        )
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

pub(super) fn store_failed(what: &str, error: anyhow::Error) -> Response {
    tracing::error!(error = %error, what, "Reading the tenants failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": what })),
    )
        .into_response()
}

pub(super) fn no_store(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// The limit and the offset a list is asked for, or the refusal.
#[allow(clippy::result_large_err)]
pub(super) fn page_of(
    params: Result<Query<ListParams>, QueryRejection>,
    default_limit: usize,
    max_limit: usize,
) -> Result<(usize, usize), Response> {
    let params = match params {
        Ok(Query(params)) => params,
        Err(rejection) => return Err(bad_request(rejection.body_text())),
    };
    let limit = params.limit.unwrap_or(default_limit);
    if !(1..=max_limit).contains(&limit) {
        return Err(bad_request(format!("limit must be from 1 to {max_limit}")));
    }
    let offset = params.offset.unwrap_or(0);
    if offset > MAX_OFFSET {
        return Err(bad_request(format!("offset must be at most {MAX_OFFSET}")));
    }
    Ok((limit, offset))
}

/// The tenant an operator's read names and the stores to read it from, or
/// the refusal.
pub(super) async fn tenant_named(
    state: &AdminTenantsState,
    identity: Option<&Extension<UserIdentity>>,
    slug: String,
) -> Result<(Tenant, Arc<dyn TenantRegistry>, Arc<dyn TenantUse>), Box<Response>> {
    operator_only(identity.map(|Extension(id)| id))?;
    let Ok(slug) = TenantId::new(slug) else {
        return Err(bad_request("slug must be a tenant's id".to_string()).into());
    };
    let (Some(tenants), Some(uses)) = (state.tenants.clone(), state.uses.clone()) else {
        return Err(no_database().into());
    };
    match tenants.one(&slug).await {
        Ok(Some(tenant)) => Ok((tenant, tenants, uses)),
        Ok(None) => Err(no_such_tenant().into()),
        Err(e) => Err(store_failed("The tenant could not be read.", e).into()),
    }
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

/// The tenant a suspension or its lifting names, the store it is written to
/// and the operator who asks, or the refusal.
#[allow(clippy::result_large_err)]
fn change_of(
    state: &AdminTenantsState,
    identity: Option<&UserIdentity>,
    slug: String,
) -> Result<(TenantId, Arc<dyn TenantRegistry>, String), Response> {
    operator_only(identity)?;
    let writer = identity.filter(|identity| {
        matches!(
            &identity.identity_kind,
            IdentityKind::Operator {
                aegis_role: AegisRole::Admin | AegisRole::Operator,
            }
        )
    });
    let Some(writer) = writer else {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "operator_role_required",
            "Suspending a tenant and opening it again take the Operator or Admin role.",
        ));
    };
    let Ok(slug) = TenantId::new(slug) else {
        return Err(bad_request("slug must be a tenant's id".to_string()));
    };
    if slug.is_system() || slug.is_consumer() {
        return Err(refusal(
            StatusCode::CONFLICT,
            "platform_tenant",
            "This tenant is the platform's own and is never suspended.",
        ));
    }
    let Some(tenants) = state.tenants.clone() else {
        return Err(no_database());
    };
    Ok((slug, tenants, writer.sub.clone()))
}

fn no_such_tenant() -> Response {
    refusal(
        StatusCode::NOT_FOUND,
        "not_found",
        "There is no such tenant.",
    )
}

fn not_changed(error: anyhow::Error) -> Response {
    tracing::error!(error = %error, "A tenant's status could not be changed");
    for_people(refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "not_changed",
        "The tenant's status could not be changed; it is as it was.",
    ))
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
    let (limit, offset) = match page_of(params, DEFAULT_LIMIT, MAX_LIMIT) {
        Ok(page) => page,
        Err(refusal) => return refusal,
    };
    let (Some(tenants), Some(uses)) = (&state.tenants, &state.uses) else {
        return no_database();
    };
    let page = match tenants.page(limit, offset).await {
        Ok(page) => page,
        Err(e) => return store_failed("The tenants could not be read.", e),
    };
    let slugs: Vec<TenantId> = page.iter().map(|tenant| tenant.slug.clone()).collect();
    let (tiers, used) = tokio::join!(
        tiers_of(uses.as_ref(), &slugs),
        CountedUse::read(uses.as_ref(), &slugs)
    );
    let rows = page.iter().map(|tenant| {
        let mut row = shown(tenant);
        let tier = tiers.as_ref().and_then(|tiers| tiers.get(&tenant.slug));
        row["tier"] = json!(tier.map(TenantTier::as_keycloak_str));
        used.show(&tenant.slug, &mut row);
        row
    });
    no_store(Value::Array(rows.collect()))
}

pub(crate) async fn read_tenant_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
) -> Response {
    let (tenant, tenants, uses) = match tenant_named(&state, identity.as_ref(), slug).await {
        Ok(named) => named,
        Err(refusal) => return *refusal,
    };
    let tier = match tenants.tier(&tenant.slug).await {
        Ok(tier) => tier,
        Err(e) => return store_failed("The tenant's plan could not be read.", e),
    };
    let only = [tenant.slug.clone()];
    let (used, model_use) = tokio::join!(
        CountedUse::read(uses.as_ref(), &only),
        model_use_of(uses.as_ref(), &tenant.slug)
    );
    let mut body = shown(&tenant);
    body["tier"] = json!(tier.as_keycloak_str());
    used.show(&tenant.slug, &mut body);
    body["model_use"] = model_use;
    for (name, limit) in limits_of(&tier) {
        body[name] = limit;
    }
    no_store(body)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Suspension {
    reason: String,
}

pub(crate) async fn suspend_tenant_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
    body: Result<Json<Suspension>, JsonRejection>,
) -> Response {
    let identity = identity.as_ref().map(|Extension(id)| id);
    let (slug, tenants, by) = match change_of(&state, identity, slug) {
        Ok(change) => change,
        Err(refusal) => return refusal,
    };
    let reason = match body {
        Ok(Json(suspension)) => suspension.reason.trim().to_string(),
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    if reason.is_empty() || reason.chars().count() > MAX_REASON {
        return bad_request(format!("reason must be 1 to {MAX_REASON} characters"));
    }
    // In a task of its own: a caller that goes away leaves no run unended.
    let suspending =
        tokio::spawn(async move { suspend(tenants, state.work, slug, by, reason).await });
    match suspending.await {
        Ok(answer) => answer,
        Err(e) => store_failed("The suspension did not finish.", e.into()),
    }
}

async fn suspend(
    tenants: Arc<dyn TenantRegistry>,
    work: Arc<dyn TenantWork>,
    slug: TenantId,
    by: String,
    reason: String,
) -> Response {
    let changed = match tenants.set_suspended(&slug, &by, Some(&reason)).await {
        Ok(SuspensionChange::Changed) => true,
        Ok(SuspensionChange::Unchanged) => false,
        Ok(SuspensionChange::NoSuchTenant) => return no_such_tenant(),
        Err(e) => return not_changed(e),
    };
    work.closed(&slug, &reason);
    match end_all(work.as_ref(), &slug).await {
        Ok(runs) if runs.left == 0 => no_store(json!({
            "slug": slug.as_str(),
            "status": "suspended",
            "changed": changed,
            "runs_ended": runs.ended,
        })),
        Ok(runs) => for_people((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "runs_left",
                "message": "The tenant is suspended, but some of its runs could not be ended. Suspend it again to try them again.",
                "runs_ended": runs.ended,
                "runs_left": runs.left,
            })),
        )),
        Err(e) => {
            tracing::error!(error = %e, tenant_id = %slug, "A suspended tenant's runs could not be read");
            for_people(refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runs_unread",
                "The tenant is suspended, but its runs could not be read, so some may go on. Suspend it again to try again.",
            ))
        }
    }
}

pub(crate) async fn resume_tenant_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
) -> Response {
    let identity = identity.as_ref().map(|Extension(id)| id);
    let (slug, tenants, by) = match change_of(&state, identity, slug) {
        Ok(change) => change,
        Err(refusal) => return refusal,
    };
    let changed = match tenants.set_suspended(&slug, &by, None).await {
        Ok(SuspensionChange::Changed) => true,
        Ok(SuspensionChange::Unchanged) => false,
        Ok(SuspensionChange::NoSuchTenant) => return no_such_tenant(),
        Err(e) => return not_changed(e),
    };
    no_store(json!({
        "slug": slug.as_str(),
        "status": "active",
        "changed": changed,
    }))
}
