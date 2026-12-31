// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a host says of its failure, as an answer and an apply's record hold
//! it: bounded, whatever its daemon sends.
//!
//! The values a call carried are taken out before the cut, never after it: a
//! cut could leave a part of one, which is then not found any more. So the cut
//! is made where each caller knows its values, and not where the error
//! arrives.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::domain::host_state::redact_secrets;
use crate::domain::workspace_secrets::{scrub_lines, SecretRef, EDGE_STEP_SECRETS_ARG};

/// The most bytes of it that are told.
const ERROR_MOST: usize = 4 * 1024;

/// `error`, or its beginning.
pub(super) fn cut(mut error: String) -> String {
    if error.len() > ERROR_MOST {
        error.truncate(error.floor_char_boundary(ERROR_MOST));
        error.push_str(" [...]");
    }
    error
}

/// `error` without the values of `secrets`, cut.
pub(super) fn without(error: String, secrets: &BTreeMap<String, String>) -> String {
    match redact_secrets(&Value::String(error), secrets) {
        Value::String(error) => cut(error),
        _ => String::new(),
    }
}

/// The values that the arguments `args` of a step's call carry.
pub(super) fn step_secrets(args: &Value) -> HashMap<SecretRef, String> {
    let sent = args.get(EDGE_STEP_SECRETS_ARG).and_then(Value::as_object);
    sent.into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((SecretRef::parse(name)?, value.as_str()?.to_string())))
        .collect()
}

/// `error` without the values of a step's `secrets`, cut.
pub(super) fn without_step_secrets(error: &str, secrets: &HashMap<SecretRef, String>) -> String {
    cut(scrub_lines(error, secrets))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_error_is_told_whole_and_a_long_one_is_cut_between_characters() {
        assert_eq!(cut("no such unit".into()), "no such unit");
        let long = cut("─".repeat(ERROR_MOST));
        assert_eq!(long, format!("{} [...]", "─".repeat(ERROR_MOST / 3)));
    }
}
