// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daily job that ends a team's plan (AEGIS ADR-111, Update
//! `a-plan-ends-2026-12-23`), where it asks Stripe, and what operators see:
//!
//! - `GET /v1/admin/team-plan-ends`: every team nothing pays for now, by name,
//!   with the day its plan ended and the day it closes, for any operator. Both
//!   days are `null` until the daily job has stored them.
//!
//! The team itself is told by `GET /v1/colony/subscription`, and its owner by
//! mail, which the web client sends.

use std::sync::Arc;

use aegis_orchestrator_core::application::team_plan_end::{
    OwnerNotice, PlanEnd, PlanEndStore, StripePlans, StripeSilent, TeamOwners, TeamPlanEndJob,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::Team;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team_plan_end::PostgresPlanEndStore;
use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{json, Value};
use sqlx::PgPool;
use stripe_billing::subscription::{ListSubscription, RetrieveSubscription};
use stripe_billing::SubscriptionStatus;

use crate::daemon::handlers::billing::{
    extract_tier_from_typed_subscription, stripe_client_from_config,
};
use crate::daemon::handlers::billing_time_limit::STRIPE_TIME_LIMIT;
use crate::daemon::handlers::payment_notice;
use crate::daemon::state::AppState;

pub(crate) type TeamPlanEnds = Arc<dyn PlanEndStore>;

/// The ends of teams' plans in the daemon's Postgres.
pub(crate) fn ends_in(pool: &PgPool) -> TeamPlanEnds {
    Arc::new(PostgresPlanEndStore::new(pool.clone()))
}

/// Stripe, asked by the daily job.
struct Stripe(stripe::Client);

/// Stripe's answer, or its silence when it took longer than a call may.
async fn in_time<T>(
    call: impl std::future::Future<Output = Result<T, stripe::StripeError>>,
) -> Result<Result<T, stripe::StripeError>, StripeSilent> {
    tokio::time::timeout(STRIPE_TIME_LIMIT, call)
        .await
        .map_err(|_| StripeSilent("no answer in time".to_string()))
}

fn silent(e: stripe::StripeError) -> StripeSilent {
    StripeSilent(e.to_string())
}

#[async_trait]
impl StripePlans for Stripe {
    async fn answers(&self) -> Result<(), StripeSilent> {
        in_time(ListSubscription::new().limit(1).send(&self.0))
            .await?
            .map(|_| ())
            .map_err(silent)
    }

    async fn pays_for_a_team(&self, subscription: &str) -> Result<bool, StripeSilent> {
        let id: stripe_billing::SubscriptionId = subscription
            .parse()
            .expect("SubscriptionId parse is infallible");
        match in_time(RetrieveSubscription::new(id).send(&self.0)).await? {
            Ok(held) => {
                let active = matches!(
                    held.status,
                    SubscriptionStatus::Active | SubscriptionStatus::Trialing
                );
                let tier = extract_tier_from_typed_subscription(&held);
                Ok(active && tier.is_some_and(|tier| tier.allows_colony()))
            }
            // Stripe's own word that there is no such subscription.
            Err(stripe::StripeError::Stripe(_, 404)) => Ok(false),
            Err(e) => Err(silent(e)),
        }
    }
}

/// The web client, which mails the owner of a team, once for each notice of
/// one end, however often it is asked.
struct WebClient {
    url: Option<String>,
    secret: Option<String>,
}

#[async_trait]
impl TeamOwners for WebClient {
    async fn tell(&self, team: &Team, end: &PlanEnd, notice: OwnerNotice) -> Result<(), String> {
        let (Some(url), Some(secret)) = (&self.url, &self.secret) else {
            return Err("this node knows no web client".to_string());
        };
        let kind = match notice {
            OwnerNotice::PlanEnded => "plan_ended",
            OwnerNotice::ClosesSoon => "closes_soon",
        };
        let notice = json!({
            "user_id": team.owner_user_id,
            "kind": kind,
            "tenant_id": team.tenant_id.as_str(),
            "team": team.display_name,
            "ended_on": end.ended_on.to_string(),
            "closes_on": end.closes_on.to_string(),
        });
        let status = payment_notice::post(url, secret, "team-plan-notice", &notice)
            .await
            .map_err(|e| e.to_string())?;
        match status.is_success() {
            true => Ok(()),
            false => Err(format!("the web client answered {status}")),
        }
    }
}

/// Run the job once a day. A node with no database or no Stripe key has no
/// job: it cannot know that a plan ended.
pub(crate) fn run_every_day(state: &AppState) {
    let (Some(store), Some(client)) = (
        state.team_plan_ends.clone(),
        state
            .billing_config
            .as_ref()
            .and_then(stripe_client_from_config),
    ) else {
        tracing::info!("teams' plans are not ended by this node: it has no database or no Stripe");
        return;
    };
    let job = TeamPlanEndJob::new(
        store,
        Arc::new(Stripe(client)),
        Arc::new(WebClient {
            url: state.zaru_url.clone(),
            secret: state.zaru_internal_secret.clone(),
        }),
        state.effective_tier_service.clone(),
        state.event_bus.clone(),
    );
    tokio::spawn(async move {
        let mut every_day = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        loop {
            every_day.tick().await;
            match job.run(chrono::Utc::now().date_naive()).await {
                Ok(done) => tracing::info!(
                    told = done.told,
                    suspended = done.suspended,
                    paid_again = done.paid_again,
                    failed = done.failed,
                    untold = done.untold,
                    "the ends of teams' plans were handled"
                ),
                Err(e) => tracing::error!(
                    error = %e,
                    "no team's plan was ended today; the next run tries again"
                ),
            }
        }
    });
}

/// The operators' route, over the daemon's own store.
pub(crate) fn routes(state: &AppState) -> Router {
    team_plan_ends_router(state.team_plan_ends.clone())
}

fn team_plan_ends_router(ends: Option<TeamPlanEnds>) -> Router {
    Router::new()
        .route("/v1/admin/team-plan-ends", get(list_ends))
        .with_state(ends)
}

/// Every team nothing pays for as the database has it now, the first to close
/// first and those without a day last. An end the daily job has not closed yet
/// does not name a team that is paid for again.
async fn teams_without_a_plan(store: &dyn PlanEndStore) -> Result<Vec<Value>, RepositoryError> {
    let ends = store.open_ends().await?;
    let mut unpaid = Vec::new();
    for team in store.teams().await? {
        if store.payments(&team).await?.paid {
            continue;
        }
        let end = ends.iter().find(|end| end.tenant_id == team.tenant_id);
        unpaid.push((end, team));
    }
    unpaid.sort_by_key(|(end, _)| (end.is_none(), end.map(|end| end.closes_on)));
    Ok(unpaid
        .iter()
        .map(|(end, team)| {
            json!({
                "tenant_id": team.tenant_id.as_str(),
                "team": team.display_name,
                "team_status": team.status.as_str(),
                "ended_on": end.map(|end| end.ended_on.to_string()),
                "closes_on": end.map(|end| end.closes_on.to_string()),
            })
        })
        .collect())
}

async fn list_ends(
    State(ends): State<Option<TeamPlanEnds>>,
    identity: Option<Extension<UserIdentity>>,
) -> Response {
    let refused = |status: StatusCode, message: &str| {
        (status, Json(json!({ "error": message }))).into_response()
    };
    let Some(Extension(identity)) = identity else {
        return refused(StatusCode::UNAUTHORIZED, "Authentication required");
    };
    if !matches!(identity.identity_kind, IdentityKind::Operator { .. }) {
        return refused(StatusCode::FORBIDDEN, "operator_required");
    }
    let Some(ends) = ends else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "This node has no database");
    };
    match teams_without_a_plan(ends.as_ref()).await {
        Ok(ends) => Json(json!({ "ends": ends })).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "the ends of teams' plans could not be read");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The ends of teams' plans could not be read",
            )
        }
    }
}

#[cfg(test)]
#[path = "team_plan_ends_tests.rs"]
mod tests;
