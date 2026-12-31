// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The check of a value by a schema with a text pattern, in a process of its
//! own (`daemon::schema_check`), with the program of this build.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use aegis_orchestrator::daemon::schema_check::{check_in, TRY};
use aegis_orchestrator_core::domain::tenant_schema::{check_here, Unmet};
use serde_json::json;

fn aegis() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_aegis"))
}

#[test]
fn a_check_in_a_process_of_its_own_answers_as_one_here() {
    const NO_TWO_DOTS: &str = r"^(?!.*\.\.)[a-z.]+$";
    for (pattern, text, matches) in [
        ("^[a-z]+$", "abc", true),
        ("^[a-z]+$", "ABC", false),
        (NO_TWO_DOTS, "a.b", true),
        (NO_TWO_DOTS, "a..b", false),
        ("a(", "a", false),
    ] {
        let (schema, value) = (json!({ "pattern": pattern }), json!(text));
        let answer = check_in(aegis(), &schema, &value);
        assert_eq!(answer.is_ok(), matches, "{pattern} {text}: {answer:?}");
        assert_eq!(answer, check_here(&schema, &value), "{pattern} {text}");
    }
}

#[test]
fn a_check_that_takes_too_long_is_ended() {
    let pattern = (0..5).fold("(?=a)(?=a)".to_string(), |inner, _| {
        format!("(?:{inner}){{1000}}")
    });
    let begun = Instant::now();
    let answer = check_in(aegis(), &json!({ "pattern": pattern }), &json!("a"));
    assert!(
        matches!(&answer, Err(Unmet::Value(why)) if why.contains("takes too long")),
        "{answer:?}"
    );
    assert!(begun.elapsed() < Duration::from_secs(60));
}

/// What the release's pipeline runs in the image: the program starts itself, as
/// a daemon does.
#[test]
fn the_program_tries_its_own_checks_out() {
    let tried = Command::new(aegis())
        .arg(TRY)
        .output()
        .expect("run the program");
    let said = String::from_utf8_lossy(&tried.stdout);
    assert!(tried.status.success(), "{said}{tried:?}");
    assert!(said.contains("one check: median"), "{said}");
}

#[test]
fn a_check_that_cannot_be_begun_accepts_nothing() {
    let nowhere = Path::new("/no/such/program");
    let answer = check_in(nowhere, &json!({ "pattern": "^[a-z]+$" }), &json!("abc"));
    assert!(
        matches!(&answer, Err(Unmet::Value(why)) if why.contains("could not check it now")),
        "{answer:?}"
    );
}
