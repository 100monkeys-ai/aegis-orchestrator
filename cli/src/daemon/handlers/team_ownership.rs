// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team is handed to another member (AEGIS ADR-111, Update
//! `ownership-transfer-2026-12-31`). The routes act on the team the request
//! names in `X-Tenant-Id`:
//!
//! - `GET /v1/colony/ownership-transfer`: the last offer and how it ended,
//!   for the Owner; the offer that waits for them and what they take on, for
//!   its receiver; `{"offer": null}` for any other member;
//! - `PUT /v1/colony/ownership-transfer` `{user_id}`: the Owner offers the
//!   team, in place of an offer that waits;
//! - `DELETE /v1/colony/ownership-transfer`: the Owner withdraws the offer;
//! - `POST /v1/colony/ownership-transfer/accept` and `.../decline`: the
//!   receiver answers.
//!
//! A suspended team's requests never get here: the tenant middleware answers
//! them 402. While no team is handed over, the offer, its acceptance and what
//! is shown of it answer 503 `handover_not_available`, and the web client then
//! offers no handover.

use std::sync::Arc;

use aegis_orchestrator_core::application::team_ownership::{
    OfferMail, OfferMailer, OfferTerms, OwnershipError, OwnershipTransferService,
};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::{TeamId, TeamRepository};
use aegis_orchestrator_core::domain::team_ownership::OwnershipOffer;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team_ownership::PgOwnershipOfferRepository;
use async_trait::async_trait;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::SecondsFormat;
use serde_json::{json, Value};

use crate::daemon::handlers::payment_notice;
use crate::daemon::state::AppState;

/// How often offers that waited past their time are ended. An offer is never
/// accepted after it, whether or not this has run.
const LAPSE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The web client, which mails an offer's receiver.
struct WebClient {
    url: String,
    secret: String,
}

#[async_trait]
impl OfferMailer for WebClient {
    async fn send(&self, mail: &OfferMail) -> Result<(), String> {
        let offer = json!({
            "user_id": mail.to_user_id,
            "tenant_id": mail.tenant_id.as_str(),
            "team": mail.team_name,
            "expires_at": mail.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        });
        let status = payment_notice::post(&self.url, &self.secret, "team-ownership-offer", &offer)
            .await
            .map_err(|e| e.without_url().to_string())?;
        match status.is_success() {
            true => Ok(()),
            false => Err(format!("the web client answered {status}")),
        }
    }
}

fn mailer(url: Option<String>, secret: Option<String>) -> Option<Arc<dyn OfferMailer>> {
    let (url, secret) = url.zip(secret)?;
    Some(Arc::new(WebClient { url, secret }))
}

#[derive(Clone)]
struct Handover {
    service: Arc<OwnershipTransferService>,
    teams: Arc<dyn TeamRepository>,
}

/// `None` on a node that keeps no teams.
fn handover(state: &AppState) -> Option<Handover> {
    let pool = state.db_pool.clone()?;
    let teams = state.team_repo.clone()?;
    let service = OwnershipTransferService::new(
        Arc::new(PgOwnershipOfferRepository::new(pool)),
        teams.clone(),
        state.membership_repo.clone()?,
        state.billing_repo.clone()?,
        state.effective_tier_service.clone(),
        mailer(state.zaru_url.clone(), state.zaru_internal_secret.clone()),
        state.event_bus.clone(),
    );
    Some(Handover {
        service: Arc::new(service),
        teams,
    })
}

/// The routes over the daemon's own stores.
pub(crate) fn routes(state: &AppState) -> Router {
    Router::new()
        .route(
            "/v1/colony/ownership-transfer",
            get(view).put(offer).delete(withdraw),
        )
        .route("/v1/colony/ownership-transfer/accept", post(accept))
        .route("/v1/colony/ownership-transfer/decline", post(decline))
        .with_state(handover(state))
}

/// End the offers nobody answered, now and then. Every node may: an offer
/// ends once.
pub(crate) fn lapse_now_and_then(state: &AppState) {
    let Some(handover) = handover(state) else {
        return;
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(LAPSE_EVERY);
        loop {
            tick.tick().await;
            if let Err(e) = handover.service.lapse(chrono::Utc::now()).await {
                tracing::warn!(error = %e, "offers of teams that waited past their time could not be ended");
            }
        }
    });
}

fn refused(status: StatusCode, error: &str, message: impl std::fmt::Display) -> Response {
    let body = json!({"error": error, "message": message.to_string()});
    (status, Json(body)).into_response()
}

fn refusal(error: OwnershipError) -> Response {
    let (status, code) = match &error {
        OwnershipError::NotAvailable => (StatusCode::SERVICE_UNAVAILABLE, "handover_not_available"),
        OwnershipError::NotOwner => (StatusCode::FORBIDDEN, "owner_only"),
        OwnershipError::NoOffer => (StatusCode::NOT_FOUND, "no_offer"),
        OwnershipError::NotAMember => (StatusCode::BAD_REQUEST, "not_a_member"),
        OwnershipError::Suspended => (StatusCode::PAYMENT_REQUIRED, "colony_suspended"),
        OwnershipError::NoPlan { payment_due: false } => {
            (StatusCode::PAYMENT_REQUIRED, "own_plan_required")
        }
        OwnershipError::NoPlan { payment_due: true } => {
            (StatusCode::PAYMENT_REQUIRED, "own_payment_due")
        }
        OwnershipError::Changed => (StatusCode::CONFLICT, "team_changed"),
        OwnershipError::NoTeam => (StatusCode::NOT_FOUND, "team_not_found"),
        OwnershipError::Repository(e) => return failed(e),
    };
    refused(status, code, error)
}

fn failed(error: &RepositoryError) -> Response {
    tracing::error!(error = %error, "a team's handover could not be read or stored");
    refused(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "The team could not be read or changed; try again.",
    )
}

/// Who asks, and about which team, or the refusal.
#[allow(clippy::result_large_err)]
async fn asked(
    handover: Option<Handover>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Result<(Arc<OwnershipTransferService>, TeamId, String), Response> {
    let Some(Extension(identity)) = identity else {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Authentication required",
        ));
    };
    let Some(handover) = handover else {
        return Err(refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "teams_not_configured",
            "This node keeps no teams.",
        ));
    };
    let Some(Extension(tenant)) = tenant.filter(|Extension(tenant)| tenant.is_team()) else {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "team_context_required",
            "Name the team in X-Tenant-Id.",
        ));
    };
    match handover.teams.find_by_tenant_id(&tenant).await {
        Ok(Some(team)) => Ok((handover.service, team.id, identity.sub)),
        Ok(None) => Err(refusal(OwnershipError::NoTeam)),
        Err(e) => Err(failed(&e)),
    }
}

fn offer_json(offer: &OwnershipOffer) -> Value {
    json!({
        "id": offer.id,
        "from_user_id": offer.from_user_id,
        "to_user_id": offer.to_user_id,
        "status": offer.status.as_str(),
        "offered_at": offer.offered_at.to_rfc3339(),
        "expires_at": offer.expires_at.to_rfc3339(),
        "closed_at": offer.closed_at.map(|at| at.to_rfc3339()),
    })
}

fn terms_json(terms: &OfferTerms) -> Value {
    json!({
        "team_tier": terms.team_tier.map(|tier| tier.as_keycloak_str()),
        "payment_due": terms.payment_due,
        "members": terms.members,
        "extra_seats": terms.extra_seats,
        "seats_billed": terms.seats_billed,
    })
}

async fn view(
    State(handover): State<Option<Handover>>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Response {
    let (service, team, caller) = match asked(handover, identity, tenant).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    match service.view(&team, &caller).await {
        Ok(seen) => Json(json!({
            "offer": seen.as_ref().map(|seen| offer_json(&seen.offer)),
            "terms": seen.as_ref().and_then(|seen| seen.terms.as_ref()).map(terms_json),
        }))
        .into_response(),
        Err(e) => refusal(e),
    }
}

#[derive(serde::Deserialize)]
struct OfferRequest {
    user_id: String,
}

async fn offer(
    State(handover): State<Option<Handover>>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    body: Result<Json<OfferRequest>, JsonRejection>,
) -> Response {
    let (service, team, caller) = match asked(handover, identity, tenant).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    let Json(to) = match body {
        Ok(to) => to,
        Err(rejection) => return rejection.into_response(),
    };
    match service.offer(&team, &caller, &to.user_id).await {
        Ok(offered) => Json(json!({
            "offer": offer_json(&offered.offer),
            "mailed": offered.mailed,
        }))
        .into_response(),
        Err(e) => refusal(e),
    }
}

async fn withdraw(
    State(handover): State<Option<Handover>>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Response {
    let (service, team, caller) = match asked(handover, identity, tenant).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    match service.withdraw(&team, &caller).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refusal(e),
    }
}

async fn accept(
    State(handover): State<Option<Handover>>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Response {
    let (service, team, caller) = match asked(handover, identity, tenant).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    match service.accept(&team, &caller).await {
        Ok(offer) => Json(json!({"offer": offer_json(&offer)})).into_response(),
        Err(e) => refusal(e),
    }
}

async fn decline(
    State(handover): State<Option<Handover>>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Response {
    let (service, team, caller) = match asked(handover, identity, tenant).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    match service.decline(&team, &caller).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refusal(e),
    }
}

#[cfg(test)]
#[path = "team_ownership_tests.rs"]
mod tests;
