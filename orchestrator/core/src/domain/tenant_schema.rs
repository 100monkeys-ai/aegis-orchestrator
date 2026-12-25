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

use serde_json::Value;

/// The keywords whose string value is a reference to another schema.
const REFERENCE_KEYWORDS: [&str; 3] = ["$ref", "$dynamicRef", "$recursiveRef"];

/// The first reference in `schema` that is not local (does not start with
/// `#`): the JSON pointer to it and the reference as written.
pub fn first_external_reference(schema: &Value) -> Option<(String, String)> {
    find_external(schema, String::new())
}

fn find_external(value: &Value, pointer: String) -> Option<(String, String)> {
    match value {
        Value::Object(map) => {
            for keyword in REFERENCE_KEYWORDS {
                if let Some(Value::String(reference)) = map.get(keyword) {
                    if !reference.starts_with('#') {
                        return Some((format!("{pointer}/{}", escape(keyword)), reference.clone()));
                    }
                }
            }
            map.iter()
                .find_map(|(key, child)| find_external(child, format!("{pointer}/{}", escape(key))))
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, child)| find_external(child, format!("{pointer}/{index}"))),
        _ => None,
    }
}

/// A JSON pointer token (RFC 6901: `~` as `~0`, `/` as `~1`).
fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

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
/// read. The refusal is a sentence for the schema's author.
pub fn compile_tenant_schema(schema: &Value) -> Result<jsonschema::Validator, String> {
    if let Some((at, reference)) = first_external_reference(schema) {
        return Err(format!(
            "the reference at {at} names {reference:?}, which is outside the schema; only a \
             local reference (one starting with #) is allowed, and nothing outside the schema \
             is fetched or read"
        ));
    }
    jsonschema::options()
        .with_retriever(NoRetrieval)
        .build(schema)
        .map_err(|e| e.to_string())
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
    fn a_schema_without_references_compiles() {
        let schema = json!({ "type": "object", "required": ["goal"] });
        let validator = compile_tenant_schema(&schema).expect("compiles");
        assert!(!validator.is_valid(&json!({})));
    }
}
