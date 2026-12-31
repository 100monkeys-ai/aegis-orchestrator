// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A tenant's JSON Schema, compiled with nothing fetched or read
//!
//! A tenant writes an agent's or a workflow's `input_schema` and a
//! manifest's validation `schema`. `jsonschema::validator_for` resolves an
//! external `$ref` with the crate's default retriever, which (features
//! `resolve-http` and `resolve-file`, on by default) GETs an `http(s)` URI
//! and opens a `file` path from inside the orchestrator: a request to
//! anything the orchestrator can reach (the cloud metadata service, OpenBao,
//! Keycloak) and a read of any JSON file on its node, whose text the
//! compile error could quote back (aegis-architecture ITEM-229).
//!
//! [`compile_tenant_schema`] compiles a tenant's schema with local
//! references only, failing closed: a `$ref`, `$dynamicRef` or
//! `$recursiveRef` that does not start with `#` is refused before the
//! compile, naming where it stands and what it names, and the compile itself
//! uses a retriever that refuses every URI, so nothing outside the schema is
//! fetched or read even through a base URI the check does not see.
//!
//! [`check_tenant_value`] is the one check of a value by such a schema. The
//! work of both is bounded before it begins ([`super::schema_limits`]), but for
//! the time a text pattern takes: a server gives a check by one to a process
//! that it can end ([`check_patterns_with`]).

use std::fmt::{self, Display, Write};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::schema_limits::{has_patterns, steps, work};

/// The most a pattern in a schema may compile to, in bytes: enough for forty
/// `\w` in a row.
const PATTERN_BYTES: usize = 2 * 1024 * 1024;

/// How often a pattern may go back and try again in one text.
const PATTERN_RETRIES: usize = 100_000;

/// The stack of a check: 32 KB for each level a schema that contains itself may
/// take. Only what is used of it takes memory.
const STACK_BYTES: usize = 32 * 1024 * 1024;

/// The most steps the check of one value may take.
const MOST_WORK: u64 = 20_000_000;

/// The most steps for which every mismatch is looked for.
const MOST_WORK_TO_LIST: u64 = 250_000;

/// The most mismatches that are told, and the longest text of one in bytes.
const MOST_MISMATCHES: usize = 20;
const LONGEST_MISMATCH: usize = 2_000;

/// The retriever of every tenant schema: it fetches and reads nothing.
struct NoRetrieval;

impl jsonschema::Retrieve for NoRetrieval {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!(
            "{} is outside the schema and is not fetched or read; only a local \
             reference (one starting with #) is resolved",
            uri.as_str()
        )
        .into())
    }
}

/// Compile a tenant's schema: local references only, nothing fetched or
/// read, and no more work than [`steps`] admits. The refusal is a sentence for
/// the schema's author.
pub fn compile_tenant_schema(schema: &Value) -> Result<jsonschema::Validator, String> {
    steps(schema)?;
    jsonschema::options()
        .with_retriever(NoRetrieval)
        .with_pattern_options(
            jsonschema::PatternOptions::fancy_regex()
                .size_limit(PATTERN_BYTES)
                .backtrack_limit(PATTERN_RETRIES),
        )
        .build(schema)
        .map_err(|e| cut(&e))
}

/// Whether an engine without look-around and back-references reads `pattern`
/// and compiles it to no more than `bytes`, as it does in a schema: there `\w`
/// is a letter, a digit or `_` of ASCII only.
pub(super) fn pattern_compiles_within(pattern: &str, bytes: usize) -> bool {
    jsonschema::options()
        .with_retriever(NoRetrieval)
        .with_pattern_options(jsonschema::PatternOptions::regex().size_limit(bytes))
        .build(&json!({ "pattern": pattern }))
        .is_ok()
}

/// Why a value is not accepted under a tenant's schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unmet {
    /// The schema itself is refused.
    Schema(String),
    /// The value does not match it, or is too large to be checked by it.
    Value(String),
}

impl Unmet {
    /// The sentence for the person who started `whose` run.
    pub fn told(self, whose: &str) -> String {
        match self {
            Self::Schema(why) => format!("{whose} input_schema is invalid: {why}"),
            Self::Value(why) => format!("Input validation failed: {why}"),
        }
    }
}

/// A check of a value by a schema: the schema first.
pub type Check = fn(&Value, &Value) -> Result<(), Unmet>;

static OF_PATTERNS: OnceLock<Check> = OnceLock::new();

/// Let `check` do each check by a schema that has a text pattern, from now on
/// and in this whole process. The first one given stays.
pub fn check_patterns_with(check: Check) {
    let _ = OF_PATTERNS.set(check);
}

/// Check `value` against a tenant's `schema`. It may take some seconds and never
/// gives the thread back, so a server runs it apart from the threads that serve
/// everybody (`application::work_apart`).
pub fn check_tenant_value(schema: &Value, value: &Value) -> Result<(), Unmet> {
    match OF_PATTERNS.get() {
        Some(check) if has_patterns(schema) => check(schema, value),
        _ => check_here(schema, value),
    }
}

/// [`check_tenant_value`] in this process, whatever the schema has.
pub fn check_here(schema: &Value, value: &Value) -> Result<(), Unmet> {
    let checked = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("tenant-schema".to_string())
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, || check(schema, value))
            .map(|thread| thread.join())
    });
    match checked {
        Ok(Ok(checked)) => checked,
        Ok(Err(_)) => Err(Unmet::Schema(
            "a check by it broke off; declare a simpler schema".to_string(),
        )),
        Err(error) => {
            tracing::error!(%error, "no thread for the check of a value by its schema");
            Err(Unmet::Value(
                "the server could not check it now; try again in a moment".to_string(),
            ))
        }
    }
}

fn check(schema: &Value, value: &Value) -> Result<(), Unmet> {
    let work = work(schema, value).map_err(Unmet::Schema)?;
    if work > MOST_WORK {
        return Err(Unmet::Value(
            "it is too large to be checked against its schema; send less, or declare a simpler \
             schema"
                .to_string(),
        ));
    }
    let compiled = compile_tenant_schema(schema).map_err(Unmet::Schema)?;
    if compiled.is_valid(value) {
        return Ok(());
    }
    // Every mismatch is held before the first is told.
    if work > MOST_WORK_TO_LIST {
        return Err(Unmet::Value(
            "it does not match its schema, and it is too large for each mismatch to be named"
                .to_string(),
        ));
    }
    Err(Unmet::Value(findings(&compiled, value).join("; ")))
}

/// What of `value` does not match, the first of it and each text cut: each
/// mismatch with its place (a JSON pointer) and the schema's own words, and
/// without the value that stands there. The text is kept in records and logs,
/// and what a run is given or an agent writes may hold a secret. The place and
/// what belongs there are enough to mend it.
pub fn findings(compiled: &jsonschema::Validator, value: &Value) -> Vec<String> {
    the_first(compiled.iter_errors(value).map(|error| {
        let at = error.instance_path().to_string();
        if at.is_empty() {
            cut(&error.masked())
        } else {
            cut(&format_args!("at {at}: {}", error.masked()))
        }
    }))
}

/// No more than [`MOST_MISMATCHES`] of `told`, and a word that there are more.
fn the_first(told: impl Iterator<Item = String>) -> Vec<String> {
    let mut found: Vec<String> = told.take(MOST_MISMATCHES + 1).collect();
    if found.len() > MOST_MISMATCHES {
        found[MOST_MISMATCHES] = "and more".to_string();
    }
    found
}

/// A text that takes no more than [`LONGEST_MISMATCH`] bytes: a mismatch quotes
/// the schema's own words, the choices of an `enum` for one, whatever their
/// size.
struct Cut(String);

impl Write for Cut {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = LONGEST_MISMATCH - self.0.len();
        if text.len() <= room {
            self.0.push_str(text);
            return Ok(());
        }
        let end = (0..=room).rev().find(|at| text.is_char_boundary(*at));
        self.0.push_str(&text[..end.unwrap_or(0)]);
        Err(fmt::Error)
    }
}

fn cut(told: &dyn Display) -> String {
    let mut text = Cut(String::new());
    if write!(text, "{told}").is_err() {
        text.0.push('…');
    }
    text.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_local_reference_compiles_and_validates() {
        let schema = json!({
            "type": "object",
            "properties": { "name": { "$ref": "#/$defs/name" } },
            "$defs": { "name": { "type": "string" } }
        });
        let validator = compile_tenant_schema(&schema).expect("a local $ref compiles");
        assert!(validator.is_valid(&json!({ "name": "x" })));
        assert!(!validator.is_valid(&json!({ "name": 1 })));
    }

    #[test]
    fn a_reference_outside_the_schema_is_refused_wherever_it_stands() {
        for (schema, at) in [
            (
                json!({ "$ref": "http://169.254.169.254/latest/meta-data" }),
                "/$ref",
            ),
            (json!({ "$ref": "https://example.com/s.json" }), "/$ref"),
            (
                json!({ "properties": { "x": { "$ref": "file:///etc/node.json#/a" } } }),
                "/properties/x/$ref",
            ),
            (
                json!({ "allOf": [{ "type": "object" }, { "$ref": "other.json" }] }),
                "/allOf/1/$ref",
            ),
            (
                json!({ "$dynamicRef": "http://127.0.0.1/s.json#meta" }),
                "/$dynamicRef",
            ),
            (
                json!({ "$recursiveRef": "//host/s.json" }),
                "/$recursiveRef",
            ),
            (
                json!({ "$defs": { "a/b": { "$ref": "s.json" } } }),
                "/$defs/a~1b/$ref",
            ),
        ] {
            let refusal = compile_tenant_schema(&schema).expect_err("must be refused");
            assert!(
                refusal.contains("outside the schema") && refusal.contains(at),
                "{schema}: {refusal}"
            );
        }
    }

    #[test]
    fn a_finding_names_the_place_and_not_the_value() {
        let schema = json!({
            "type": "object",
            "required": ["goal"],
            "properties": { "goal": {}, "size": { "type": "integer" } },
        });
        let validator = compile_tenant_schema(&schema).expect("compiles");
        assert_eq!(
            findings(&validator, &json!({})),
            ["\"goal\" is a required property"]
        );
        let found = findings(&validator, &json!({ "goal": 1, "size": "cornerstone" }));
        let [found] = &found[..] else {
            panic!("{found:?}");
        };
        assert!(found.starts_with("at /size: "), "{found}");
        assert!(found.contains("integer"), "{found}");
        assert!(!found.contains("cornerstone"), "{found}");
    }

    /// A run's input and a declared output are told the place, the schema's
    /// own words and nothing of what stands there.
    #[test]
    fn a_value_that_does_not_fit_is_not_repeated() {
        let schema = json!({
            "type": "object",
            "properties": {
                "size": { "type": "integer" },
                "pace": { "enum": ["slow", "fast"] },
                "word": { "type": "string", "maxLength": 4 }
            }
        });
        let value = json!({ "size": "cornerstone", "pace": "cornerstone", "word": "cornerstone" });
        let Err(Unmet::Value(why)) = check_tenant_value(&schema, &value) else {
            panic!("it does not fit");
        };
        assert!(!why.contains("cornerstone"), "{why}");
        for told in [
            "at /size: value is not of type \"integer\"",
            "at /pace: value is not one of \"slow\" or \"fast\"",
            "at /word: value is longer than 4 characters",
        ] {
            assert!(why.contains(told), "{told}: {why}");
        }
    }

    #[test]
    fn a_schema_without_references_compiles() {
        let schema = json!({ "type": "object", "required": ["goal"] });
        let validator = compile_tenant_schema(&schema).expect("compiles");
        assert!(!validator.is_valid(&json!({})));
    }
}
