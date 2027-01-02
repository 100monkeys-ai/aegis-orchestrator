// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Tells the web client which accounts are erased, so that it erases what it
//! holds of them: conversations, settings, sessions. It is told of every one
//! each day, and passes over those it holds nothing of, so a request that
//! fails is not repeated before the next day.

use serde_json::json;
use tracing::error;

use super::payment_notice::post;

/// The most accounts the web client takes in one request.
const PER_REQUEST: usize = 100;

/// Name `persons` to the web client. How many requests it did not take: each
/// is logged, and holds up none of the others.
pub(crate) async fn tell(url: &str, secret: &str, persons: &[String]) -> usize {
    let mut failed = 0;
    for part in persons.chunks(PER_REQUEST) {
        let why = match post(url, secret, "accounts-erased", &json!({ "user_ids": part })).await {
            Ok(status) if status.is_success() => continue,
            Ok(status) => status.to_string(),
            Err(e) => e.without_url().to_string(),
        };
        error!(%why, accounts = part.len(), "the web client did not erase every account it was told of");
        failed += 1;
    }
    failed
}

#[cfg(test)]
#[path = "erased_accounts_tests.rs"]
mod tests;
