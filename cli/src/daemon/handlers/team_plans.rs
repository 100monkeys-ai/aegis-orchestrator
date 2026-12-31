// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An operator gives a team its plan by hand (AEGIS ADR-111, Update
//! `plan-by-hand-2026-12-23`; DEC-111 clause 9). The routes:
//!
//! - `GET /v1/admin/tenants/{slug}/plan`: the plan the team holds now and
//!   every one it was given, for any operator;
//! - `PUT /v1/admin/tenants/{slug}/plan` `{tier, until, reason}`: give the
//!   team Business or Enterprise until a day, replacing the plan it holds;
//! - `DELETE /v1/admin/tenants/{slug}/plan` `{reason}`: end it early;
//! - `GET /v1/admin/team-plans`: every given plan that holds now, the first
//!   to end first, for any operator.
//!
//! Giving and ending take the `Admin` or `Operator` role. Neither writes
//! anything to Stripe or to `tenant_subscriptions`. No tool of a chat, an
//! agent or a workflow does either.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use chrono::{NaiveDate, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

use aegis_orchestrator_core::application::effective_tier_service::EffectiveTierService;
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::{Team, TeamRepository};
use aegis_orchestrator_core::domain::team_plan_grant::{
    plan_reason, GivenPlan, PlanOperator, PlanToGive, TeamPlanGrantRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::PostgresTeamPlanGrantRepository;

use crate::daemon::handlers::billing::reconcile_team_suspension_with;
use crate::daemon::state::AppState;

pub(crate) type TeamPlanGrants = Arc<dyn TeamPlanGrantRepository>;

#[derive(Clone)]
pub(crate) struct TeamPlansState {
    /// `None` when the node has no Postgres pool, as `teams` then is; every
    /// route then answers 503 to an authorised caller.
    pub(crate) grants: Option<TeamPlanGrants>,
    pub(crate) teams: Option<Arc<dyn TeamRepository>>,
    /// Recomputes the members' tiers after an act.
    pub(crate) tiers: Option<Arc<dyn EffectiveTierService>>,
    /// Tells every node that a team was resumed.
    pub(crate) event_bus: Arc<EventBus>,
}

/// The given plans in the daemon's Postgres.
pub(crate) fn grants_in(pool: &PgPool) -> TeamPlanGrants {
    Arc::new(PostgresTeamPlanGrantRepository::new(pool.clone()))
}

/// The routes over the daemon's own stores.
pub(crate) fn routes(state: &AppState) -> Router {
    team_plans_router(TeamPlansState {
        grants: state.team_plan_grants.clone(),
        teams: state.team_repo.clone(),
        tiers: state.effective_tier_service.clone(),
        event_bus: state.event_bus.clone(),
    })
}

fn team_plans_router(state: TeamPlansState) -> Router {
    Router::new()
        .route("/v1/admin/team-plans", get(list_plans))
        .route(
            "/v1/admin/tenants/{slug}/plan",
            get(get_plan).put(give_plan).delete(end_plan),
        )
        .with_state(state)
}

#[derive(serde::Deserialize)]
pub(crate) struct GivePlanRequest {
    tier: String,
    until: String,
    reason: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct EndPlanRequest {
    reason: String,
}

fn refused(status: StatusCode, error: &str, message: impl std::fmt::Display) -> Response {
    let body = json!({"error": error, "message": message.to_string()});
    (status, Json(body)).into_response()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

/// The operator a request acts as, or its refusal.
#[allow(clippy::result_large_err)]
fn authorize(
    identity: &Option<Extension<UserIdentity>>,
    access: Access,
) -> Result<PlanOperator, Response> {
    let Some(Extension(identity)) = identity else {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Authentication required",
        ));
    };
    let IdentityKind::Operator { aegis_role } = &identity.identity_kind else {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "operator_required",
            "Plans given by hand are restricted to operators.",
        ));
    };
    if access == Access::Write && !matches!(aegis_role, AegisRole::Admin | AegisRole::Operator) {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "operator_role_required",
            "Giving or ending a plan takes the Operator or Admin role.",
        ));
    }
    Ok(PlanOperator {
        sub: identity.sub.clone(),
        name: identity.name.clone().or_else(|| identity.email.clone()),
    })
}

fn failed(e: RepositoryError) -> Response {
    tracing::error!(error = %e, "reading or writing a team's given plan failed");
    crate::daemon::fault_answer::for_people(refused(
        StatusCode::INTERNAL_SERVER_ERROR,
        "plan_store_failed",
        "The team's plan could not be read or written; nothing was changed.",
    ))
}

fn no_database() -> Response {
    refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "no_database",
        "This node keeps no teams: it has no database.",
    )
}

/// The team whose tenant is `slug`. A person's own tenant, and any other
/// that is not a team's, cannot be given a plan (G1).
#[allow(clippy::result_large_err)]
async fn team_of(teams: &dyn TeamRepository, slug: &str) -> Result<Team, Response> {
    let tenant = TenantId::new(slug)
        .ok()
        .filter(TenantId::is_team)
        .ok_or_else(|| {
            refused(
                StatusCode::BAD_REQUEST,
                "not_a_team",
                "Only a team can be given a plan. A team's tenant begins with t-.",
            )
        })?;
    match teams.find_by_tenant_id(&tenant).await {
        Ok(Some(team)) => Ok(team),
        Ok(None) => Err(refused(
            StatusCode::NOT_FOUND,
            "team_not_found",
            format!("There is no team {slug}."),
        )),
        Err(e) => Err(failed(e)),
    }
}

/// A given plan as operators see it.
fn shown(plan: &GivenPlan, today: NaiveDate) -> Value {
    let mut record = plan.record();
    let holds = plan.holds_on(today);
    record["holds"] = json!(holds);
    record["ends_soon"] = json!(holds && plan.ends_soon(today));
    record
}

/// The team's status after an act, read again: `null` when it cannot be.
async fn status_now(teams: &dyn TeamRepository, team: &Team) -> Value {
    match teams.find_by_tenant_id(&team.tenant_id).await {
        Ok(Some(team)) => json!(team.status.as_str()),
        _ => Value::Null,
    }
}

async fn list_plans(
    State(state): State<TeamPlansState>,
    identity: Option<Extension<UserIdentity>>,
) -> Response {
    if let Err(refusal) = authorize(&identity, Access::Read) {
        return refusal;
    }
    let Some(grants) = state.grants else {
        return no_database();
    };
    match grants.holding().await {
        Ok(plans) => {
            let today = Utc::now().date_naive();
            let plans: Vec<Value> = plans.iter().map(|plan| shown(plan, today)).collect();
            Json(json!({ "plans": plans })).into_response()
        }
        Err(e) => failed(e),
    }
}

async fn get_plan(
    State(state): State<TeamPlansState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
) -> Response {
    if let Err(refusal) = authorize(&identity, Access::Read) {
        return refusal;
    }
    let (Some(grants), Some(teams)) = (state.grants, state.teams) else {
        return no_database();
    };
    let team = match team_of(teams.as_ref(), &slug).await {
        Ok(team) => team,
        Err(refusal) => return refusal,
    };
    match grants.history(&team.tenant_id).await {
        Ok(history) => {
            let today = Utc::now().date_naive();
            let held = history.iter().find(|plan| plan.holds_on(today));
            let given: Vec<Value> = history.iter().map(|plan| shown(plan, today)).collect();
            Json(json!({
                "tenant": team.tenant_id.as_str(),
                "team": team.display_name,
                "team_status": team.status.as_str(),
                "plan": held.map(|plan| shown(plan, today)),
                "history": given,
            }))
            .into_response()
        }
        Err(e) => failed(e),
    }
}

async fn give_plan(
    State(state): State<TeamPlansState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
    body: Result<Json<GivePlanRequest>, JsonRejection>,
) -> Response {
    let operator = match authorize(&identity, Access::Write) {
        Ok(operator) => operator,
        Err(refusal) => return refusal,
    };
    let (Some(grants), Some(teams)) = (state.grants, state.teams) else {
        return no_database();
    };
    let Json(asked) = match body {
        Ok(asked) => asked,
        Err(rejection) => return rejection.into_response(),
    };
    let today = Utc::now().date_naive();
    let plan = match PlanToGive::parse(&asked.tier, &asked.until, &asked.reason, today) {
        Ok(plan) => plan,
        Err(refusal) => return refused(StatusCode::BAD_REQUEST, "plan_refused", refusal),
    };
    let team = match team_of(teams.as_ref(), &slug).await {
        Ok(team) => team,
        Err(refusal) => return refusal,
    };
    let given = match grants.give(&team.tenant_id, &plan, &operator).await {
        Ok(given) => given,
        Err(e) => return failed(e),
    };
    tracing::info!(
        tenant_id = %team.tenant_id,
        tier = plan.tier.as_keycloak_str(),
        until = %plan.until,
        operator = %operator.sub,
        "An operator gave a team its plan"
    );
    // A suspended team with a plan goes on, as after a payment (G5). The plan
    // is stored by now, so a failure is logged and `team_status` shows it.
    if let Some(tiers) = &state.tiers {
        let followed = reconcile_team_suspension_with(
            teams.as_ref(),
            tiers.as_ref(),
            &team.tenant_id,
            &plan.tier,
            Some((&state.event_bus, "")),
        )
        .await;
        if let Err(e) = followed {
            tracing::error!(
                error = %e,
                tenant_id = %team.tenant_id,
                "A team's plan is stored, but its status or its members' tiers did not follow"
            );
        }
    }
    Json(json!({
        "plan": shown(&given.plan, today),
        "replaced": given.replaced.as_ref().map(GivenPlan::record),
        "team_status": status_now(teams.as_ref(), &team).await,
    }))
    .into_response()
}

async fn end_plan(
    State(state): State<TeamPlansState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
    body: Result<Json<EndPlanRequest>, JsonRejection>,
) -> Response {
    let operator = match authorize(&identity, Access::Write) {
        Ok(operator) => operator,
        Err(refusal) => return refusal,
    };
    let (Some(grants), Some(teams)) = (state.grants, state.teams) else {
        return no_database();
    };
    let Json(asked) = match body {
        Ok(asked) => asked,
        Err(rejection) => return rejection.into_response(),
    };
    let reason = match plan_reason(&asked.reason) {
        Ok(reason) => reason,
        Err(refusal) => return refused(StatusCode::BAD_REQUEST, "plan_refused", refusal),
    };
    let team = match team_of(teams.as_ref(), &slug).await {
        Ok(team) => team,
        Err(refusal) => return refusal,
    };
    let ended = match grants.end(&team.tenant_id, &reason, &operator).await {
        Ok(Some(ended)) => ended,
        Ok(None) => {
            return refused(
                StatusCode::NOT_FOUND,
                "no_given_plan",
                format!("The team {slug} holds no given plan."),
            )
        }
        Err(e) => return failed(e),
    };
    tracing::info!(
        tenant_id = %team.tenant_id,
        operator = %operator.sub,
        "An operator ended a team's given plan"
    );
    if let Some(tiers) = &state.tiers {
        if let Err(e) = tiers.recompute_for_team(&team.id).await {
            tracing::warn!(
                error = %e,
                team_id = %team.id,
                "failed to recompute the members' tiers"
            );
        }
    }
    Json(json!({
        "ended": ended.record(),
        "team_status": status_now(teams.as_ref(), &team).await,
    }))
    .into_response()
}

#[cfg(test)]
#[path = "team_plans_tests.rs"]
mod tests;
