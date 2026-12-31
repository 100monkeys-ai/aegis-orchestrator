// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a person is told of a fault of the platform: one sentence with a request
//! id. The log keeps the text of the fault under that id.

use std::fmt::Display;

/// The one sentence for `error`, a fault of ours that stopped `what`.
pub fn fault_sentence(what: &str, error: &dyn Display) -> String {
    let request_id = uuid::Uuid::new_v4();
    tracing::error!(%request_id, what, %error, "a request failed");
    format!(
        "The request could not be completed because of an internal error. If you need help, \
         report request id {request_id}."
    )
}

#[cfg(test)]
#[path = "told_tests.rs"]
mod tests;
