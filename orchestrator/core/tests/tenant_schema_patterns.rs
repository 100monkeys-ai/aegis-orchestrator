// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Which checks a server hands to `check_patterns_with`. What is handed over
//! holds for the whole process, so this test has a program of its own.

use aegis_orchestrator_core::domain::tenant_schema::{
    check_patterns_with, check_tenant_value, Unmet,
};
use serde_json::{json, Value};

fn elsewhere(_: &Value, _: &Value) -> Result<(), Unmet> {
    Err(Unmet::Value("asked elsewhere".to_string()))
}

#[test]
fn only_a_check_by_a_text_pattern_is_done_elsewhere() {
    check_patterns_with(elsewhere);
    let value = json!({ "a": "b" });
    let asked = Err(Unmet::Value("asked elsewhere".to_string()));
    for schema in [
        json!({ "properties": { "a": { "pattern": "^[a-z]+$" } } }),
        json!({ "patternProperties": { "^[a-z]+$": {} } }),
        json!({ "$ref": "#/$defs/a", "$defs": { "a": { "propertyNames": { "pattern": "a|b" } } } }),
        json!({ "unevaluatedProperties": { "pattern": "a|b" } }),
    ] {
        assert_eq!(check_tenant_value(&schema, &value), asked, "{schema}");
    }
    for schema in [
        json!({ "properties": { "a": { "type": "string" } } }),
        json!({ "properties": { "pattern": { "default": "(" } } }),
    ] {
        assert_eq!(check_tenant_value(&schema, &value), Ok(()), "{schema}");
    }
}
