// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The routes of a team's handover (AEGIS ADR-111, Update
//! `ownership-transfer-2026-12-31`): what the web client is sent, and how a
//! refusal is answered. The web client here is a stand-in on this machine: no
//! mail leaves these tests.

use super::*;

fn mail() -> OfferMail {
    OfferMail {
        tenant_id: TenantId::from_string("t-11111111-2222-3333-4444-555555555555").unwrap(),
        team_name: "Acme".to_string(),
        to_user_id: "heir-1".to_string(),
        expires_at: "2027-01-08T00:00:00Z".parse().unwrap(),
    }
}

#[tokio::test]
async fn the_web_client_is_told_whom_to_mail_about_which_team() {
    for (status, sent) in [(200, true), (404, false), (502, false)] {
        let mut web = mockito::Server::new_async().await;
        let told = web
            .mock("POST", "/api/internal/team-ownership-offer")
            .match_header("authorization", "Bearer example")
            .match_body(mockito::Matcher::Json(json!({
                "user_id": "heir-1",
                "tenant_id": "t-11111111-2222-3333-4444-555555555555",
                "team": "Acme",
                "expires_at": "2027-01-08T00:00:00Z",
            })))
            .with_status(status)
            .create_async()
            .await;
        let mailer = mailer(Some(web.url()), Some("example".to_string()))
            .expect("a node that knows its web client");
        assert_eq!(mailer.send(&mail()).await.is_ok(), sent, "{status}");
        told.assert_async().await;
    }
    assert!(mailer(None, Some("example".to_string())).is_none());
}

async fn told(error: OwnershipError) -> (u16, Value) {
    let answer = refusal(error);
    let status = answer.status().as_u16();
    let bytes = axum::body::to_bytes(answer.into_body(), 1 << 16)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// A receiver who cannot pay is told what is missing: a plan, or a payment.
#[tokio::test]
async fn a_refusal_names_what_is_missing() {
    for (error, status, code) in [
        (OwnershipError::NotOwner, 403, "owner_only"),
        (OwnershipError::NoOffer, 404, "no_offer"),
        (OwnershipError::NotAMember, 400, "not_a_member"),
        (OwnershipError::Suspended, 402, "colony_suspended"),
        (
            OwnershipError::NoPlan { payment_due: false },
            402,
            "own_plan_required",
        ),
        (
            OwnershipError::NoPlan { payment_due: true },
            402,
            "own_payment_due",
        ),
        (OwnershipError::Changed, 409, "team_changed"),
    ] {
        let (answered, body) = told(error).await;
        assert_eq!(answered, status, "{code}");
        assert_eq!(body["error"], code);
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
}

/// While no team is handed over, a person is told so in plain words.
#[tokio::test]
async fn a_handover_that_is_switched_off_is_said_to_be_not_available_yet() {
    let (status, body) = told(OwnershipError::NotAvailable).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"], "handover_not_available");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("not available yet"), "{message}");
}

/// A fault of the store is a 500 that does not say how the store failed.
#[tokio::test]
async fn a_fault_of_the_store_is_not_told_in_its_words() {
    let fault = RepositoryError::Database("relation team_x is missing".to_string());
    let (status, body) = told(OwnershipError::Repository(fault)).await;
    assert_eq!(status, 500);
    assert!(!body.to_string().contains("team_x"), "{body}");
}
