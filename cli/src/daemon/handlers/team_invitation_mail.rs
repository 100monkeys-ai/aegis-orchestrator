// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Hands a team invitation to the web client, which mails it to the invitee
//! through its mail provider (AEGIS ADR-111 §Invitation Flow, ADR-074). The
//! invitation token leaves this process in that one request and in nothing
//! else: no answer to the inviter and no log line holds it.

use std::sync::Arc;

use aegis_orchestrator_core::application::team_service::{InvitationMail, InvitationMailer};
use async_trait::async_trait;
use chrono::SecondsFormat;
use serde_json::json;

use crate::daemon::handlers::payment_notice;

struct WebClient {
    url: String,
    secret: String,
}

#[async_trait]
impl InvitationMailer for WebClient {
    async fn send(&self, mail: &InvitationMail) -> Result<(), String> {
        let invitation = json!({
            "invitation_id": mail.invitation_id.to_string(),
            "invitee_email": mail.invitee_email,
            "token": mail.token,
            "team": mail.team_name,
            "expires_at": mail.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            "sent_by": mail.sent_by_user_id,
        });
        let status = payment_notice::post(&self.url, &self.secret, "team-invitation", &invitation)
            .await
            .map_err(|e| e.without_url().to_string())?;
        match status.is_success() {
            true => Ok(()),
            false => Err(format!("the web client answered {status}")),
        }
    }
}

/// The mailer of a node that knows its web client and the secret they share.
/// Any other node has none, and its team service invites nobody.
pub(crate) fn mailer(
    url: Option<String>,
    secret: Option<String>,
) -> Option<Arc<dyn InvitationMailer>> {
    let (url, secret) = url.zip(secret)?;
    Some(Arc::new(WebClient { url, secret }))
}

#[cfg(test)]
#[path = "team_invitation_mail_tests.rs"]
mod tests;
