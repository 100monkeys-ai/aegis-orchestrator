// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the web client is sent of a team invitation, and when the invitation
//! counts as sent (AEGIS ADR-111 §Invitation Flow). The web client here is a
//! stand-in on this machine: no mail leaves these tests.

use super::*;

use aegis_orchestrator_core::domain::team::{TeamId, TeamInvitationId};

const TOKEN: &str = "Mk7-team-invitation-mail-token-marker";

fn mail() -> InvitationMail {
    InvitationMail {
        invitation_id: TeamInvitationId::new(),
        team_id: TeamId::new(),
        team_name: "Acme".to_string(),
        invitee_email: "invitee@example.com".to_string(),
        token: TOKEN.into(),
        expires_at: "2027-01-08T00:00:00Z".parse().unwrap(),
        sent_by_user_id: "owner-1".to_string(),
    }
}

fn mailer_to(web: &mockito::Server) -> Arc<dyn InvitationMailer> {
    mailer(Some(web.url()), Some("example".to_string()))
        .expect("a node that knows its web client")
}

#[tokio::test]
async fn the_web_client_is_sent_the_invitation_and_its_token() {
    let mut web = mockito::Server::new_async().await;
    let sent = web
        .mock("POST", "/api/internal/team-invitation")
        .match_header("authorization", "Bearer example")
        .match_body(mockito::Matcher::PartialJson(json!({
            "invitee_email": "invitee@example.com",
            "token": TOKEN,
            "team": "Acme",
            "expires_at": "2027-01-08T00:00:00Z",
            "sent_by": "owner-1",
        })))
        .with_status(200)
        .create_async()
        .await;
    let handed_over = mailer_to(&web).send(&mail()).await;
    assert_eq!(handed_over, Ok(()));
    sent.assert_async().await;
}

/// Any other answer leaves the invitation unsent, and the reason this node
/// logs never holds the token.
#[tokio::test]
async fn an_invitation_is_sent_only_when_the_web_client_says_so() {
    for status in [400, 401, 404, 502] {
        let mut web = mockito::Server::new_async().await;
        let _answer = web
            .mock("POST", "/api/internal/team-invitation")
            .with_status(status)
            .create_async()
            .await;
        let reason = mailer_to(&web)
            .send(&mail())
            .await
            .expect_err("an answer that is no success");
        assert!(!reason.contains(TOKEN), "{status}: {reason}");
    }
}

#[test]
fn only_a_node_that_knows_its_web_client_has_a_mailer() {
    let url = || Some("https://zaru.test".to_string());
    let secret = || Some("example".to_string());
    assert!(mailer(None, secret()).is_none());
    assert!(mailer(url(), None).is_none());
    assert!(mailer(None, None).is_none());
    assert!(mailer(url(), secret()).is_some());
}
