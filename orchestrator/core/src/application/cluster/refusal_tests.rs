// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::{anyhow, Context};

use super::{refused, told};

#[test]
fn a_refusal_is_told_in_its_own_words() {
    let error = refused("Challenge expired");
    assert_eq!(told("a challenge", &error), "Challenge expired");
}

#[test]
fn a_fault_is_told_in_one_sentence_with_a_request_id() {
    let error = Err::<(), _>(anyhow!("db-1:5432 timed out"))
        .context("reading a challenge")
        .expect_err("a fault");
    let sentence = told("a challenge", &error);
    assert!(sentence.contains("request id"), "{sentence}");
    for inner in ["db-1", "reading", "a challenge"] {
        assert!(!sentence.contains(inner), "{sentence}");
    }
}
