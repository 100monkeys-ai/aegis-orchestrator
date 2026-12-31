// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Reading and comparing the stored versions of a state (zaru ITEM-2333).

use super::*;
use serde_json::json;

fn stored(version: i32, status: HostStateStatus, text: &str) -> StateVersion {
    StateVersion {
        version,
        status,
        manifest_yaml: text.to_string(),
        created_by: "alice".to_string(),
        created_at: chrono::DateTime::parse_from_rfc3339("2026-12-31T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    }
}

/// Three versions, the newest first, as a store answers them.
fn three() -> Vec<StateVersion> {
    vec![
        stored(3, HostStateStatus::Active, "a: 1\nb: 3\nc: 1\n"),
        stored(2, HostStateStatus::Archived, "a: 1\nb: 2\nc: 1\n"),
        stored(1, HostStateStatus::Archived, "a: 1\n"),
    ]
}

#[test]
fn equal_texts_differ_in_no_line() {
    assert_eq!(line_diff("a\nb\n", "a\nb\n"), "  a\n  b");
}

#[test]
fn a_changed_line_is_removed_then_added_between_the_lines_kept() {
    assert_eq!(
        line_diff("a: 1\nb: 2\nc: 1\n", "a: 1\nb: 3\nc: 1\n"),
        "  a: 1\n- b: 2\n+ b: 3\n  c: 1"
    );
}

#[test]
fn lines_added_and_removed_keep_their_order() {
    assert_eq!(
        line_diff("a\nb\nc\nd\n", "b\nc\nx\nd\ne\n"),
        "- a\n  b\n  c\n+ x\n  d\n+ e"
    );
}

/// Past the most line pairs that are compared, every line that differs is
/// still shown, removed or added, and none is lost.
#[test]
fn texts_too_long_to_compare_pair_by_pair_are_still_told_apart_exactly() {
    let lines = |prefix: &str| -> String { (0..2100).map(|i| format!("{prefix}{i}\n")).collect() };
    let diff = line_diff(
        &format!("same\n{}end\n", lines("o")),
        &format!("same\n{}end\n", lines("n")),
    );
    let shown: Vec<&str> = diff.lines().collect();
    assert_eq!(shown.len(), 4202);
    assert_eq!(shown[0], "  same");
    assert_eq!(shown[1], "- o0");
    assert_eq!(shown[2100], "- o2099");
    assert_eq!(shown[2101], "+ n0");
    assert_eq!(shown[4200], "+ n2099");
    assert_eq!(shown[4201], "  end");
}

#[test]
fn a_version_is_named_by_a_whole_number_of_one_or_more() {
    assert_eq!(version_number(None, "version"), Ok(None));
    assert_eq!(version_number(Some(&json!(null)), "version"), Ok(None));
    assert_eq!(version_number(Some(&json!(2)), "version"), Ok(Some(2)));
    assert_eq!(version_number(Some(&json!("2")), "version"), Ok(Some(2)));
    for refused in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("two"),
        json!(""),
        json!(true),
        json!(5_000_000_000_i64),
    ] {
        let sentence = version_number(Some(&refused), "against").unwrap_err();
        assert!(sentence.contains("`against`"), "{refused}: {sentence}");
    }
}

#[test]
fn a_read_lists_every_version_without_its_text() {
    let answer = read("web", &three(), None, None).unwrap();
    assert_eq!(answer["name"], "web");
    let listed = answer["versions"].as_array().unwrap();
    let numbers: Vec<Value> = listed.iter().map(|v| v["version"].clone()).collect();
    assert_eq!(numbers, vec![json!(3), json!(2), json!(1)]);
    assert_eq!(listed[0]["status"], "active");
    assert_eq!(listed[1]["status"], "archived");
    assert_eq!(listed[0]["created_by"], "alice");
    assert_eq!(listed[0]["created_at"], "2026-12-31T10:00:00+00:00");
    assert_eq!(
        listed[0]["manifest_sha256"],
        json!(manifest_sha256("a: 1\nb: 3\nc: 1\n"))
    );
    assert!(
        listed.iter().all(|v| v.get("manifest_yaml").is_none()),
        "{answer}"
    );
    assert!(answer.get("version").is_none(), "{answer}");
    assert!(answer.get("compared").is_none(), "{answer}");
}

#[test]
fn an_older_version_is_read_whole() {
    let answer = read("web", &three(), Some(1), None).unwrap();
    assert_eq!(
        answer["version"],
        json!({
            "name": "web", "version": 1, "status": "archived", "manifest_yaml": "a: 1\n",
            "created_by": "alice", "created_at": "2026-12-31T10:00:00+00:00",
        })
    );
    assert!(answer.get("compared").is_none(), "{answer}");
}

#[test]
fn two_versions_are_compared_from_the_one_named_against() {
    let answer = read("web", &three(), Some(3), Some(2)).unwrap();
    assert_eq!(
        answer["compared"],
        json!({
            "from": 2, "to": 3, "changed": true,
            "diff": "  a: 1\n- b: 2\n+ b: 3\n  c: 1",
        })
    );
    // With no `version`, the active one is what the older is compared with.
    let to_active = read("web", &three(), None, Some(1)).unwrap();
    assert_eq!(to_active["compared"]["to"], 3);
    assert_eq!(to_active["compared"]["diff"], "  a: 1\n+ b: 3\n+ c: 1");
    let same = read("web", &three(), Some(2), Some(2)).unwrap();
    assert_eq!(same["compared"]["changed"], false);
    assert_eq!(same["compared"]["diff"], "  a: 1\n  b: 2\n  c: 1");
}

#[test]
fn a_version_that_was_never_stored_is_refused_by_naming_those_that_were() {
    for (version, against) in [(Some(9), None), (Some(3), Some(9)), (None, Some(9))] {
        let refused = read("web", &three(), version, against).unwrap_err();
        assert_eq!(refused, "web has no version 9; it has 3, 2, 1");
    }
}

#[test]
fn an_archived_state_is_compared_only_between_versions_that_are_named() {
    let mut all = three();
    all[0].status = HostStateStatus::Archived;
    let refused = read("web", &all, None, Some(1)).unwrap_err();
    assert!(refused.contains("no active version"), "{refused}");
    assert!(read("web", &all, Some(3), Some(1)).is_ok());
    assert_eq!(
        none_active("web", &all),
        "web is archived; its versions 3, 2, 1 are kept: name one as `version` to read it"
    );
}
