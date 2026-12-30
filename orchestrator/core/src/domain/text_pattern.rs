// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A search pattern a tenant writes
//!
//! A pattern is short to write and can compile to very much: `\w` alone takes
//! about 45 KB, and `{150}` takes it a hundred and fifty times. [`compile`]
//! holds each pattern of a tenant to a size. How long it may look at a text is
//! for the caller to bound (`application::work_apart`).

use regex::{Error, Regex, RegexBuilder};

/// The longest pattern, in bytes.
const LONGEST: usize = 16 * 1024;

/// The most a pattern may compile to, in bytes: enough for eighty `\w` in a
/// row.
const MOST_BYTES: usize = 4 * 1024 * 1024;

/// The most a pattern keeps of what it learned while it matched, in bytes, for
/// each of its matching automata.
const MOST_KEPT: usize = 2 * 1024 * 1024;

/// Compile a tenant's pattern. The refusal is a sentence for its author.
pub fn compile(pattern: &str) -> Result<Regex, String> {
    compile_within(pattern, MOST_BYTES)
}

/// [`compile`], for a pattern that may compile to no more than `bytes`. What it
/// keeps while it matches is held to about as much.
pub fn compile_within(pattern: &str, bytes: usize) -> Result<Regex, String> {
    if pattern.len() > LONGEST {
        return Err(format!("the pattern is longer than {} KB", LONGEST / 1024));
    }
    RegexBuilder::new(pattern)
        .size_limit(bytes)
        .dfa_size_limit(bytes.min(MOST_KEPT))
        .build()
        .map_err(|error| match error {
            Error::CompiledTooBig(_) => {
                "the pattern asks for too much; repeat less in it".to_string()
            }
            error => error.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_pattern_is_compiled() {
        for pattern in ["^fi", r"[\w.-]{1,64}@\w+", r"(?i)error|warn(ing)?"] {
            assert!(compile(pattern).is_ok(), "{pattern}");
        }
    }

    #[test]
    fn a_pattern_is_held_to_its_length_and_its_size() {
        let long = compile(&"a".repeat(LONGEST + 1)).expect_err("too long");
        assert!(long.contains("longer than 16 KB"), "{long}");
        let large = compile(r"\w{150}").expect_err("too large");
        assert!(large.contains("asks for too much"), "{large}");
        assert!(compile("a(").is_err());
    }
}
