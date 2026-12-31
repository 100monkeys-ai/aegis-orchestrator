// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Tells the web client that a person's payment is due, or that their plan
//! ended over one. The web client mails the person, once for each, however
//! often it is told: Stripe sends an event for every try at a card, and sends
//! one again that was not finished.

use std::time::Duration;

use serde::Serialize;
use tracing::{error, warn};

use crate::daemon::handlers::billing::Unfinished;

/// How long the web client may take; it answers once the mail is sent.
const TIME_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PaymentNoticeKind {
    /// The payment for the period that began did not go through.
    Due,
    /// The plan ended, and that payment was never made.
    Ended,
}

/// One thing to tell a person. The subscription, the end of its period and
/// the kind together say whether they were told of it before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PaymentNotice {
    pub(crate) user_id: String,
    pub(crate) kind: PaymentNoticeKind,
    pub(crate) plan: &'static str,
    pub(crate) subscription_id: String,
    /// In seconds since the epoch, as Stripe has it.
    pub(crate) period_end: Option<i64>,
}

/// Post `notice` to one of the web client's internal routes; the status it
/// answers.
pub(super) async fn post(
    url: &str,
    secret: &str,
    route: &str,
    notice: &impl Serialize,
) -> Result<reqwest::StatusCode, reqwest::Error> {
    let answer = reqwest::Client::new()
        .post(format!("{url}/api/internal/{route}"))
        .bearer_auth(secret)
        .timeout(TIME_LIMIT)
        .json(notice)
        .send()
        .await?;
    Ok(answer.status())
}

/// Send `notice` to the web client. An error is one that may pass. A node
/// that knows no web client tells nobody.
pub(crate) async fn send(
    url: Option<&str>,
    secret: Option<&str>,
    notice: &PaymentNotice,
) -> Result<(), Unfinished> {
    let (Some(url), Some(secret)) = (url, secret) else {
        return Ok(());
    };
    let step = "telling a person of a payment";
    let status = post(url, secret, "payment-notice", notice)
        .await
        .map_err(Unfinished::at(step))?;
    if status.is_success() {
        return Ok(());
    }
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(Unfinished::at(step)(status));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        warn!(
            subscription_id = notice.subscription_id,
            "The web client has no route for payment notices yet; nobody is told"
        );
    } else {
        error!(
            %status,
            subscription_id = notice.subscription_id,
            "The web client refused a payment notice; nobody is told"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "payment_notice_tests.rs"]
mod tests;
