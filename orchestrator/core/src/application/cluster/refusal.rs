// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a node, or the person who runs it, is told of a call that failed.
//!
//! A call between nodes, and the first calls of a machine that is being added,
//! fail with a refusal its caller can act on or with a fault of the platform. A
//! refusal is made with [`refused`] and told as it is. Of anything else
//! [`told`] says one sentence with a request id, and the log keeps the text.

use crate::application::told::fault_sentence;
use crate::domain::for_people::ForPeople;

/// A refusal, in the sentence its caller is told.
pub(crate) fn refused(why: impl Into<String>) -> anyhow::Error {
    ForPeople(why.into()).into()
}

/// What the caller is told of `error`, which stopped `what`.
pub(crate) fn told(what: &str, error: &anyhow::Error) -> String {
    match error.downcast_ref::<ForPeople>() {
        Some(refusal) => refusal.to_string(),
        None => fault_sentence(what, &format!("{error:#}")),
    }
}

#[cfg(test)]
#[path = "refusal_tests.rs"]
mod tests;
