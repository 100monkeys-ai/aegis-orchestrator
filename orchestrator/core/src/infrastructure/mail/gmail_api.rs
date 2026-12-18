// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The Gmail API, by which an OAuth mailbox sends (AEGIS ADR-125's Update of
//! 2026-12-17).
//!
//! An OAuth mailbox is a Google mailbox: the binding is a mailbox only when
//! Google's mail scope [`super::XOAUTH2_MAIL_SCOPE`] was granted (the Update
//! of 2026-10-07 clause 10, 8a). It reads over IMAP with `XOAUTH2`, and it
//! sends through the Gmail API over HTTPS on the same access token, never
//! over SMTP: a host whose provider drops outbound SMTP ports (465 and 587)
//! still sends, because nothing but port 443 is used. The scope
//! `https://mail.google.com/` covers `users.messages.send` and
//! `users.getProfile`, so no new consent is asked.
//!
//! - **Sending:** `POST /gmail/v1/users/me/messages/send` with `{"raw":
//!   <the RFC 5322 message, base64url>}`, and `threadId` for a reply, so the
//!   reply joins the thread in the sender's own Gmail. Gmail files the sent
//!   message under `SENT` itself.
//! - **The check at connect:** `GET /gmail/v1/users/me/profile` answers the
//!   account the token is for; it must be the mailbox's address.
//!
//! The host is fixed ([`GMAIL_API_BASE`], HTTPS only, no redirects): no
//! setting a person gives can point it anywhere else. A refusal is a
//! [`MailboxCheckFailure`] of protocol [`MailProtocol::GmailApi`] carrying
//! Google's status and message, with the token redacted.

use super::wire::failure;
use super::{MailProtocol, MailboxCheckFailure};
use crate::domain::secrets::SensitiveString;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use std::time::Duration;

/// Where the Gmail API is reached: Google's host, over HTTPS.
pub const GMAIL_API_BASE: &str = "https://gmail.googleapis.com";

/// The longest one Gmail API request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What Gmail answered for a sent message: its id and its thread's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailSent {
    pub id: String,
    pub thread_id: Option<String>,
}

/// The Gmail API client the OAuth mailboxes send and are checked through.
#[derive(Clone)]
pub struct GmailApi {
    client: reqwest::Client,
    base: String,
}

impl std::fmt::Debug for GmailApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GmailApi")
            .field("base", &self.base)
            .finish()
    }
}

impl Default for GmailApi {
    fn default() -> Self {
        Self::new()
    }
}

impl GmailApi {
    /// The production client: [`GMAIL_API_BASE`], HTTPS only, no redirects.
    pub fn new() -> Self {
        Self::build(GMAIL_API_BASE.to_string(), true)
    }

    /// A client against another base (tests use a loopback stand-in over
    /// plain HTTP).
    pub fn with_base(base: impl Into<String>) -> Self {
        Self::build(base.into().trim_end_matches('/').to_string(), false)
    }

    fn build(base: String, https_only: bool) -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(https_only)
            .build()
            .expect("the Gmail API client builds");
        Self { client, base }
    }

    /// Send `raw`, an RFC 5322 message, as the account `token` is for; in
    /// the thread `thread_id` when given.
    pub async fn send(
        &self,
        token: &SensitiveString,
        raw: &[u8],
        thread_id: Option<&str>,
    ) -> Result<GmailSent, MailboxCheckFailure> {
        let mut body = json!({ "raw": URL_SAFE_NO_PAD.encode(raw) });
        if let Some(thread_id) = thread_id {
            body["threadId"] = json!(thread_id);
        }
        let request = self
            .client
            .post(format!("{}/gmail/v1/users/me/messages/send", self.base))
            .bearer_auth(token.expose())
            .json(&body);
        let answer = self.call(token, request).await?;
        let id = answer["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| fail(token, "Gmail accepted the message but answered no id"))?;
        Ok(GmailSent {
            id: id.to_string(),
            thread_id: answer["threadId"].as_str().map(str::to_string),
        })
    }

    /// The address of the account `token` is for (`users.getProfile`).
    pub async fn profile_address(
        &self,
        token: &SensitiveString,
    ) -> Result<String, MailboxCheckFailure> {
        let request = self
            .client
            .get(format!("{}/gmail/v1/users/me/profile", self.base))
            .bearer_auth(token.expose());
        let answer = self.call(token, request).await?;
        answer["emailAddress"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| fail(token, "Gmail's profile answered no emailAddress"))
    }

    /// Run `request`; a status other than 2xx is a failure carrying it and
    /// Google's `error.message`.
    async fn call(
        &self,
        token: &SensitiveString,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, MailboxCheckFailure> {
        let response = request
            .send()
            .await
            .map_err(|e| fail(token, &format!("the Gmail API could not be reached: {e}")))?;
        let status = response.status();
        let text = response.text().await.map_err(|e| {
            fail(
                token,
                &format!("the Gmail API's answer could not be read: {e}"),
            )
        })?;
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let message = parsed["error"]["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text.chars().take(200).collect());
            return Err(fail(
                token,
                &format!("the Gmail API answered {}: {message}", status.as_u16()),
            ));
        }
        Ok(parsed)
    }
}

fn fail(token: &SensitiveString, reply: &str) -> MailboxCheckFailure {
    failure(MailProtocol::GmailApi, reply, &[token.expose().to_string()])
}
