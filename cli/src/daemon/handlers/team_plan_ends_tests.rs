// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the daily job takes from Stripe's answers, and who reads the ends of
//! teams' plans (AEGIS ADR-111, Update `a-plan-ends-2026-12-23`).

use super::*;

use aegis_orchestrator_core::application::team_plan_end::Payments;
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::tenancy::TenantTier;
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

/// Whether the owner of a team was told, by the answers of a web client.
async fn told(web: &mockito::Server, notice: OwnerNotice) -> bool {
    let team = Team::provision("Acme".into(), "owner-1".into(), TenantTier::Business).unwrap();
    let end = ThreeTeams::end(&team);
    let client = WebClient {
        url: Some(web.url()),
        secret: Some("example".to_string()),
    };
    client.tell(&team, &end, notice).await.is_ok()
}

#[tokio::test]
async fn the_web_client_is_sent_which_owner_to_tell_and_when_the_team_closes() {
    for (notice, kind) in [
        (OwnerNotice::PlanEnded, "plan_ended"),
        (OwnerNotice::ClosesSoon, "closes_soon"),
    ] {
        let mut web = mockito::Server::new_async().await;
        let sent = web
            .mock("POST", "/api/internal/team-plan-notice")
            .match_header("authorization", "Bearer example")
            .match_body(mockito::Matcher::PartialJson(json!({
                "user_id": "owner-1",
                "kind": kind,
                "team": "Acme",
                "ended_on": "2027-01-01",
                "closes_on": "2027-01-15",
            })))
            .with_status(200)
            .create_async()
            .await;
        assert!(told(&web, notice).await, "{kind}");
        sent.assert_async().await;
    }
}

/// Any other answer leaves the owner untold, so the next day tries again.
#[tokio::test]
async fn an_owner_is_told_only_when_the_web_client_says_so() {
    for status in [400, 401, 404, 502] {
        let mut web = mockito::Server::new_async().await;
        let _answer = web
            .mock("POST", "/api/internal/team-plan-notice")
            .with_status(status)
            .create_async()
            .await;
        assert!(!told(&web, OwnerNotice::PlanEnded).await, "{status}");
    }
    let team = Team::provision("Acme".into(), "owner-1".into(), TenantTier::Business).unwrap();
    let end = ThreeTeams::end(&team);
    let nowhere = WebClient {
        url: None,
        secret: None,
    };
    let answer = nowhere.tell(&team, &end, OwnerNotice::PlanEnded).await;
    assert!(answer.is_err());
}

/// Three teams: "Paid", whose last end the daily job has not closed yet,
/// "Unseen", which the job has not seen without a plan yet, and "Closing".
struct ThreeTeams(Vec<Team>);

impl ThreeTeams {
    fn new() -> Self {
        let team = |name: &str| {
            Team::provision(name.into(), "owner-1".into(), TenantTier::Business).unwrap()
        };
        Self(vec![team("Paid"), team("Unseen"), team("Closing")])
    }

    fn end(team: &Team) -> PlanEnd {
        PlanEnd {
            tenant_id: team.tenant_id.clone(),
            ended_on: "2027-01-01".parse().unwrap(),
            closes_on: "2027-01-15".parse().unwrap(),
            paid_again_on: None,
        }
    }
}

#[async_trait]
impl PlanEndStore for ThreeTeams {
    async fn teams(&self) -> Result<Vec<Team>, RepositoryError> {
        Ok(self.0.clone())
    }
    async fn save_team(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn payments(&self, team: &Team) -> Result<Payments, RepositoryError> {
        Ok(Payments {
            paid: team.display_name == "Paid",
            stripe_subscriptions: Vec::new(),
        })
    }
    async fn end_of(&self, tenant: &TenantId) -> Result<Option<PlanEnd>, RepositoryError> {
        let team = self.0.iter().find(|team| team.tenant_id == *tenant);
        Ok(team
            .filter(|team| team.display_name != "Unseen")
            .map(Self::end))
    }
    async fn open_ends(&self) -> Result<Vec<PlanEnd>, RepositoryError> {
        Ok(vec![Self::end(&self.0[0]), Self::end(&self.0[2])])
    }
    async fn save_end(&self, _: &PlanEnd) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[tokio::test]
async fn operators_alone_read_every_team_nothing_pays_for() {
    let iam = identity_provider(&[
        ("readonly", operator(AegisRole::Readonly), ""),
        ("consumer", consumer("consumer-sub"), ""),
    ]);
    let teams = ThreeTeams::new();
    let closing = teams.0[2].tenant_id.as_str().to_string();
    let router = team_plan_ends_router(Some(Arc::new(teams)));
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
    // The first to close first; one without a day yet is named too.
    let ends = body["ends"].as_array().unwrap();
    let names: Vec<&Value> = ends.iter().map(|end| &end["team"]).collect();
    assert_eq!(names, ["Closing", "Unseen"], "{body}");
    assert_eq!(
        ends[0],
        json!({
            "tenant_id": closing,
            "team": "Closing",
            "team_status": "active",
            "ended_on": "2027-01-01",
            "closes_on": "2027-01-15",
        })
    );
    assert_eq!(ends[1]["closes_on"], Value::Null);
    assert_eq!(read(Some("consumer")).await.0, 403);
    assert_eq!(read(None).await.0, 401);
}
