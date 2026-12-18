// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A webhook source's name is its required label; its optional note says
//! what it is for, and is edited by registering the source again.

use aegis_orchestrator_core::domain::webhook_source::{WebhookSourceSpec, NOTE_MAX_CHARS};
use serde_json::json;

fn spec(body: serde_json::Value) -> WebhookSourceSpec {
    let mut base = json!({"workflow": "ci"});
    base.as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    serde_json::from_value(base).unwrap()
}

#[test]
fn a_note_is_kept_trimmed_and_a_blank_one_is_none() {
    assert_eq!(
        spec(json!({"note": "  GitHub pushes to example/site "})).note(),
        Some("GitHub pushes to example/site")
    );
    assert_eq!(spec(json!({"note": "   "})).note(), None);
    assert_eq!(spec(json!({})).note(), None);
    let saved = serde_json::to_value(spec(json!({"note": "GitHub pushes"}))).unwrap();
    assert_eq!(saved["note"], json!("GitHub pushes"));
}

#[test]
fn a_note_longer_than_the_limit_is_a_problem() {
    let long = "x".repeat(NOTE_MAX_CHARS + 1);
    let problems = spec(json!({ "note": long })).problems("site-pushes");
    assert!(problems.iter().any(|p| p.contains("note")), "{problems:?}");
    let fits = "x".repeat(NOTE_MAX_CHARS);
    assert!(spec(json!({ "note": fits }))
        .problems("site-pushes")
        .is_empty());
}
