// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a manifest's refusal says: the place and what belongs there.

use super::*;
use serde::Deserialize;
use serde_json::json;

/// A text no refusal may repeat.
const HELD: &str = "corner \"9\" piece";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Sample {
    name: String,
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    size: Option<u16>,
    #[serde(default)]
    pace: Option<Pace>,
    #[serde(default)]
    word: Option<Word>,
    #[serde(default)]
    host: Option<Host>,
    #[serde(default)]
    either: Option<Either>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Step {
    #[serde(flatten)]
    kind: Kind,
    #[serde(default)]
    visits: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind")]
#[allow(dead_code)]
enum Kind {
    Run { command: String },
    Wait,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Pace {
    Slow,
    Fast,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum Either {
    Flag(bool),
    List(Vec<u8>),
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
struct Word(#[allow(dead_code)] String);

impl TryFrom<String> for Word {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Err(format!("{text:?} is no word: write {text} in one word"))
    }
}

/// A type that writes what it refuses in small letters, as a host's name is
/// read.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
struct Host(#[allow(dead_code)] String);

impl TryFrom<String> for Host {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Err(format!("{} is no TEXT of a host", text.to_lowercase()))
    }
}

fn refused(value: serde_json::Value) -> String {
    let value = serde_yaml::to_value(value).expect("YAML holds it");
    let refusal = manifest::<Sample>(value).expect_err("it is no sample");
    assert!(!refusal.contains("corner"), "{refusal}");
    refusal
}

#[test]
fn a_refusal_names_the_place_and_what_belongs_there() {
    for (value, says) in [
        (json!({}), "`name` is missing"),
        (
            json!([HELD]),
            "a map of its fields belongs here, not a list",
        ),
        (
            json!({ "name": [HELD] }),
            "name: a string belongs here, not a list",
        ),
        (
            json!({ "name": "n", "size": HELD }),
            "size: u16 belongs here, not text",
        ),
        (
            json!({ "name": "n", "size": 70000 }),
            "size: u16 belongs here, and this is a whole number that is not",
        ),
        (
            json!({ "name": "n", "pace": HELD }),
            "pace: one of these belongs here: slow, fast",
        ),
        (
            json!({ "name": "n", "either": HELD }),
            "either: none of the shapes it may have fits",
        ),
        (
            json!({ "name": "n", "steps": [{ "kind": "Wait" }, { "kind": "Run" }] }),
            "steps, entry 2: `command` is missing",
        ),
        (
            json!({ "name": "n", "steps": [{ "kind": "Wait", "visits": HELD }] }),
            "steps, entry 1, visits: u32 belongs here, not text",
        ),
        (
            json!({ "name": "n", "steps": [{ "kind": HELD }] }),
            "steps, entry 1: one of these belongs here: Run, Wait",
        ),
    ] {
        assert_eq!(refused(value.clone()), says, "{value}");
    }
}

/// The names a person gives entries of a map are not fields.
#[test]
fn an_entry_of_a_map_is_named_by_its_number() {
    let env = json!({ "a": "text", HELD: { "x": 1 } });
    assert_eq!(
        refused(json!({ "name": "n", "env": env })),
        "env, entry 2 in alphabetical order: a string belongs here, not a map"
    );
    let unknown = refused(json!({ "name": "n", HELD: 1 }));
    assert!(
        unknown.starts_with("it has a field it does not take; it takes name, env,"),
        "{unknown}"
    );
}

/// A type's own sentence stays, without what it repeats of the manifest.
#[test]
fn a_types_own_sentence_shows_no_text_of_the_manifest() {
    assert_eq!(
        refused(json!({ "name": "n", "word": HELD })),
        "word: \"…\" is no word: write … in one word"
    );
}

/// Also where the type wrote it in small letters. The sentence's own capital
/// letters stay, though the manifest holds the same word in small ones.
#[test]
fn a_types_own_sentence_shows_no_text_it_wrote_in_small_letters() {
    assert_eq!(
        refused(json!({ "name": "n", "host": "Corner.Example" })),
        "host: … is no TEXT of a host"
    );
    assert_eq!(
        refused(json!({ "name": "n", "host": "text" })),
        "host: … is no TEXT of a host"
    );
}

#[test]
fn text_that_is_not_yaml_is_refused_with_its_line() {
    let refusal = yaml_value::<Value>(&format!("name: n\nenv: [{HELD}\n")).expect_err("not YAML");
    assert!(
        refusal.starts_with("the text cannot be read as YAML, at line "),
        "{refusal}"
    );
    assert!(!refusal.contains("corner"), "{refusal}");
    let refusal = yaml_value::<Value>("cornerstone: 1\ncornerstone: 2\n").expect_err("a key twice");
    assert!(
        refusal.starts_with("a map names one key twice"),
        "{refusal}"
    );
    assert!(!refusal.contains("corner"), "{refusal}");
    let refusal = yaml_value::<Value>("a: *corner\n").expect_err("no anchor");
    assert!(!refusal.contains("corner"), "{refusal}");
}

#[test]
fn what_fits_is_read() {
    let value = json!({ "name": "n", "size": 7, "pace": "fast", "steps": [{ "kind": "Wait" }] });
    let read = from_json::<Sample>(value).expect("a sample");
    assert_eq!((read.name.as_str(), read.size), ("n", Some(7)));
}
