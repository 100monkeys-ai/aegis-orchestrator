// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Which text patterns of a tenant's JSON Schema a later limit refuses
//!
//! A later release matches a schema's patterns by an engine that goes through a
//! text once. It has no look-around and no back-references, and holds each
//! pattern to [`PATTERN_BYTES`]. Until then such a pattern is accepted, and
//! [`refusal`] says what its author will be told.

use regex::{Error, Regex};

use super::tenant_schema::pattern_compiles_within;

/// The most a pattern may then compile to, in bytes.
const PATTERN_BYTES: usize = 256 * 1024;

/// Why `pattern` is not accepted, to be read after the place where it stands.
pub(super) fn refusal(pattern: &str) -> Option<&'static str> {
    if pattern_compiles_within(pattern, PATTERN_BYTES) {
        return None;
    }
    let Err(Error::Syntax(why)) = Regex::new(pattern) else {
        return Some(
            "asks for too much; repeat less in it, and set the length of the text with minLength \
             and maxLength",
        );
    };
    Some(if why.contains("look-around, including") {
        "looks ahead or behind, with (?=, (?!, (?<= or (?<!, which is not accepted; write what \
         the text may be without it, and what the text must not hold as a pattern of its own \
         under \"not\""
    } else if why.contains("backreferences are not supported") {
        "names again what a group before it matched, as \\1 does, which is not accepted; write \
         out the texts it may match"
    } else {
        "cannot be read; check its brackets and its backslashes"
    })
}
