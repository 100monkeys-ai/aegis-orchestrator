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
    find_external(schema, String::new())
}

/// The refusal of a schema at `field` with a reference outside itself, as a
/// sentence for its author; `None` when every reference is local.
pub fn external_reference_refusal(field: &str, schema: &Value) -> Option<String> {
    first_external_reference(schema).map(|(at, reference)| {
        format!(
            "{field}: the reference at {at} names {reference:?}, which is outside the schema; \
             only a local reference (one starting with #) is allowed"
        )
    })
}

fn find_external(value: &Value, pointer: String) -> Option<(String, String)> {
    match value {
        Value::Object(map) => {
            for keyword in REFERENCE_KEYWORDS {
                if let Some(Value::String(reference)) = map.get(keyword) {
                    if !reference.starts_with('#') {
                        let at = format!("{pointer}/{}", escape(keyword));
                        return Some((at, reference.clone()));
                    }
                }
            }
            for (key, child) in map {
                let at = format!("{pointer}/{}", escape(key));
                if let Some(found) = find_external(child, at) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                if let Some(found) = find_external(child, format!("{pointer}/{index}")) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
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
