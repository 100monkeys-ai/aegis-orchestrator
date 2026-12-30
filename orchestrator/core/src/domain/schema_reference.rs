// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # References a tenant's JSON Schema makes outside itself
//!
//! A tenant writes an agent's or a workflow's `input_schema`. A `$ref`,
//! `$dynamicRef` or `$recursiveRef` that does not start with `#` names a
//! document outside the schema: an `http(s)` URI, a `file` path or a
//! relative document. Compiling one with `jsonschema`'s default retriever
//! makes the orchestrator fetch or read it (aegis-architecture ITEM-229).
//! The deploy, update and registration paths refuse such a schema with
//! [`first_external_reference`], so it is never stored; stored definitions
//! stay loadable, and the run-time compile refuses them on its own.

use serde_json::Value;

/// The keywords whose string value is a reference to another schema.
const REFERENCE_KEYWORDS: [&str; 3] = ["$ref", "$dynamicRef", "$recursiveRef"];

/// The first reference in `schema` that is not local (does not start with
/// `#`): the JSON pointer to it and the reference as written.
pub fn first_external_reference(schema: &Value) -> Option<(String, String)> {
    // The pointer is put together on the way back, so only for what is found.
    let within = |token: &str, child: &Value| {
        first_external_reference(child)
            .map(|(at, reference)| (format!("/{}{at}", escape(token)), reference))
    };
    match schema {
        Value::Object(map) => REFERENCE_KEYWORDS
            .iter()
            .find_map(|keyword| match map.get(*keyword) {
                Some(Value::String(reference)) if !reference.starts_with('#') => {
                    Some((format!("/{}", escape(keyword)), reference.clone()))
                }
                _ => None,
            })
            .or_else(|| map.iter().find_map(|(key, child)| within(key, child))),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, child)| within(&index.to_string(), child)),
        _ => None,
    }
}

/// Why the schema at `field` is not stored, as a sentence for its author: a
/// reference outside itself, or more work than a schema may ask for
/// ([`super::schema_limits`]).
pub fn schema_refusal(field: &str, schema: &Value) -> Option<String> {
    super::schema_limits::steps(schema)
        .err()
        .map(|why| format!("{field}: {why}"))
}

/// A JSON pointer token (RFC 6901: `~` as `~0`, `/` as `~1`).
fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_reference_outside_the_schema_is_found_wherever_it_stands() {
        for (schema, at) in [
            (json!({ "$ref": "http://169.254.169.254/" }), "/$ref"),
            (
                json!({ "properties": { "x": { "$ref": "file:///etc/a.json" } } }),
                "/properties/x/$ref",
            ),
            (
                json!({ "allOf": [{}, { "$ref": "other.json" }] }),
                "/allOf/1/$ref",
            ),
            (
                json!({ "$defs": { "a/b": { "$ref": "s.json" } } }),
                "/$defs/a~1b/$ref",
            ),
        ] {
            assert_eq!(
                first_external_reference(&schema).map(|(found, _)| found),
                Some(at.to_string()),
                "{schema}"
            );
        }
    }

    #[test]
    fn a_local_reference_or_none_is_not() {
        for schema in [
            json!({ "properties": { "a": { "$ref": "#/$defs/a" } }, "$defs": { "a": {} } }),
            json!({ "type": "object" }),
        ] {
            assert_eq!(first_external_reference(&schema), None, "{schema}");
        }
    }
}
