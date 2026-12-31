// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the daily job takes from Stripe's answers, and who reads the ends of
//! teams' plans (AEGIS ADR-111, Update `a-plan-ends-2026-12-23`).

use super::*;

use aegis_orchestrator_core::application::team_plan_end::{Payments, PlanEnd};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::Team;
use aegis_orchestrator_core::domain::tenant::TenantId;

use crate::daemon::handlers::stripe_stand_in::{
    line, list, price, subscription, with, Answer, StripeStandIn,
};
use crate::daemon::handlers::test_support::{consumer, identity_provider, operator, send, serve};

fn held(tier: &str, status: &str) -> Answer {
    let plan = line("si_base", price("base", tier, "month", 9_900), 1);
    Answer::ok(with(subscription(vec![plan]), json!({ "status": status })))
}

#[tokio::test]
async fn only_an_active_plan_for_a_team_pays_and_a_fault_is_silence() {
    let missing = Answer::refused(404, "invalid_request_error", "resource_missing");
    let limited = Answer::refused(429, "invalid_request_error", "rate_limit");
    for (case, answer, expected) in [
        ("active", held("business", "active"), Some(true)),
        ("for one person", held("pro", "active"), Some(false)),
        ("ended", held("business", "canceled"), Some(false)),
        ("unpaid", held("business", "past_due"), Some(false)),
        ("gone", missing, Some(false)),
        ("turned away", limited, None),
        ("a fault", Answer::fault(), None),
        ("a lost answer", held("business", "canceled").lost(), None),
    ] {
        let stand_in = StripeStandIn::start().await;
        stand_in.answers("GET /v1/subscriptions/sub_1", answer);
        let stripe = Stripe(stand_in.client.clone());
        let paid = stripe.pays_for_a_team("sub_1").await;
        assert_eq!(paid.ok(), expected, "{case}");
    }
}

#[tokio::test]
async fn stripe_answers_or_is_silent() {
    let stand_in = StripeStandIn::start().await;
    stand_in
        .answers("GET /v1/subscriptions", Answer::ok(list(vec![])))
        .answers("GET /v1/subscriptions", Answer::fault());
    let stripe = Stripe(stand_in.client.clone());
    assert!(stripe.answers().await.is_ok());
    assert!(stripe.answers().await.is_err());
}

/// A store with one open end.
struct OneEnd;

#[async_trait]
impl PlanEndStore for OneEnd {
    async fn teams(&self) -> Result<Vec<Team>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn save_team(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn payments(&self, _: &Team) -> Result<Payments, RepositoryError> {
        Ok(Payments::default())
    }
    async fn end_of(&self, _: &TenantId) -> Result<Option<PlanEnd>, RepositoryError> {
        Ok(None)
    }
    async fn open_ends(&self) -> Result<Vec<PlanEnd>, RepositoryError> {
        Ok(vec![PlanEnd {
            tenant_id: TenantId::new("t-0123456789abcdef0123456789abcdef").unwrap(),
            ended_on: "2027-01-01".parse().unwrap(),
            closes_on: "2027-01-15".parse().unwrap(),
            paid_again_on: None,
        }])
    }
    async fn save_end(&self, _: &PlanEnd) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[tokio::test]
async fn operators_alone_read_which_teams_close_and_when() {
    let iam = identity_provider(&[
        ("readonly", operator(AegisRole::Readonly), ""),
        ("consumer", consumer("consumer-sub"), ""),
    ]);
    let router = team_plan_ends_router(Some(Arc::new(OneEnd)));
    let base = serve(router, Some(iam), None).await;
    let read = |who: Option<&'static str>| {
        let base = base.clone();
        async move {
            let path = "/v1/admin/team-plan-ends";
            send(&base, &reqwest::Method::GET, path, &None, who).await
        }
    };
    let (status, body) = read(Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ends"][0]["closes_on"], "2027-01-15");
    assert_eq!(read(Some("consumer")).await.0, 403);
    assert_eq!(read(None).await.0, 401);
}
