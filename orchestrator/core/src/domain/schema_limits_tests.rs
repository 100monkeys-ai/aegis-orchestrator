// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use serde_json::{json, Map, Value};

use super::{extent, later_refusal, steps, work};
use crate::domain::schema_reference::schema_refusal;
use crate::domain::tenant_schema::{check_tenant_value, compile_tenant_schema, Unmet};

/// Definitions `d0` to `d<count>`, each `of` its number, `d0` checked.
fn definitions(count: usize, of: impl Fn(usize) -> Value) -> Value {
    let named: Map<String, Value> = (0..=count).map(|n| (format!("d{n}"), of(n))).collect();
    json!({ "$ref": "#/$defs/d0", "$defs": named })
}

fn next(n: usize) -> Value {
    json!({ "$ref": format!("#/$defs/d{}", n + 1) })
}

/// Refused by the count, by the compile and where a manifest is stored.
fn refused(schema: &Value) -> String {
    let why = steps(schema).expect_err("the schema is refused");
    assert_eq!(compile_tenant_schema(schema).err().as_ref(), Some(&why));
    assert_eq!(
        schema_refusal("spec.input_schema", schema),
        Some(format!("spec.input_schema: {why}"))
    );
    why
}

#[test]
fn a_definition_that_names_the_next_one_twice_is_counted_for_each_time() {
    let doubling = definitions(40, |n| match n {
        40 => json!({ "type": "string" }),
        _ => json!({ "allOf": [next(n), next(n)] }),
    });
    let why = refused(&doubling);
    assert!(why.contains("more than 10000 steps"), "{why}");
}

#[test]
fn parts_that_are_checked_again_for_what_is_left_over_count_again() {
    let mut nested = json!({ "type": "object" });
    for _ in 0..8 {
        nested = json!({ "allOf": [nested], "unevaluatedProperties": false });
    }
    let why = refused(&nested);
    assert!(why.contains("more than 10000 steps"), "{why}");
}

/// A part names itself for the same value again, whatever stands between.
#[test]
fn a_schema_that_goes_round_in_place_is_refused() {
    let each_names_all = definitions(3, |_| {
        let all: Vec<Value> = (0..=3)
            .map(|n| json!({ "$ref": format!("#/$defs/d{n}") }))
            .collect();
        json!({ "anyOf": all })
    });
    let whole = json!({ "not": { "$ref": "#" } });
    let beside_a_step = definitions(2, |n| match n {
        2 => json!({ "allOf": [{ "$ref": "#/$defs/d1" }] }),
        _ => json!({ "properties": { "below": next(n) }, "if": next(n) }),
    });
    for schema in [each_names_all, whole, beside_a_step] {
        let why = refused(&schema);
        assert!(why.contains("names itself again"), "{why}");
    }
}

/// A folder in folders, `levels` deep, the innermost with this `name`.
fn folders(levels: usize, name: &Value) -> Value {
    (0..levels).fold(
        json!({ "name": name }),
        |inner, _| json!({ "name": "folder", "folders": [inner, { "name": "empty" }] }),
    )
}

#[test]
fn a_tree_is_checked_to_its_last_level() {
    let tree = json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": { "type": "string" },
            "folders": { "type": "array", "items": { "$ref": "#" } }
        },
        "additionalProperties": false
    });
    assert_eq!(schema_refusal("spec.input_schema", &tree), None);
    let good = folders(40, &json!("last"));
    assert_eq!(check_tenant_value(&tree, &good), Ok(()));
    let Err(Unmet::Value(why)) = check_tenant_value(&tree, &folders(40, &json!(7))) else {
        panic!("a name is a text");
    };
    // The place and what belongs there, not what stands there.
    assert!(why.starts_with("at /folders/0/folders/0/"), "{why}");
    assert!(
        why.ends_with("/name: value is not of type \"string\""),
        "{why}"
    );
}

/// Several branches name the whole, and a value goes down only one of them.
#[test]
fn a_condition_made_of_conditions_is_checked() {
    let several = json!({ "type": "array", "items": { "$ref": "#/$defs/condition" } });
    let schema = json!({
        "$ref": "#/$defs/condition",
        "$defs": {
            "condition": {
                "oneOf": [
                    { "type": "string" },
                    { "type": "object", "required": ["all"], "properties": { "all": several } },
                    { "type": "object", "required": ["any"], "properties": { "any": several } },
                    {
                        "type": "object",
                        "required": ["not"],
                        "properties": { "not": { "$ref": "#/$defs/condition" } }
                    }
                ]
            }
        }
    });
    let value = (0..15).fold(
        json!("ready"),
        |inner, _| json!({ "all": [{ "any": [inner, "late"] }, { "not": "closed" }] }),
    );
    assert_eq!(check_tenant_value(&schema, &value), Ok(()));
}

/// Each level is checked twice as often as the one above it.
#[test]
fn a_value_too_deep_for_a_doubling_schema_is_not_checked() {
    let schema = json!({
        "properties": { "child": { "allOf": [{ "$ref": "#" }, { "$ref": "#" }] } }
    });
    let deep = |levels: usize| {
        let mut value = json!({});
        for _ in 0..levels {
            value = json!({ "child": value });
        }
        value
    };
    assert_eq!(check_tenant_value(&schema, &deep(5)), Ok(()));
    let checked = check_tenant_value(&schema, &deep(60));
    assert!(
        matches!(&checked, Err(Unmet::Value(why)) if why.contains("too large")),
        "{checked:?}"
    );
}

/// The short way goes down 3 levels for each level of the value and the long one
/// 53, so the check may go down 24 times 53.
#[test]
fn a_known_part_is_held_to_the_depth_of_each_way_to_it() {
    let around = json!({ "$ref": "#" });
    let long = (0..50).fold(around.clone(), |way, _| json!({ "allOf": [way] }));
    let schema = json!({ "properties": { "next": { "allOf": [around, long] } } });
    let value = |levels: usize| (0..levels).fold(json!({}), |next, _| json!({ "next": next }));
    assert_ne!(work(&schema, &value(4)), Ok(u64::MAX));
    assert_eq!(work(&schema, &value(24)), Ok(u64::MAX));
}

#[test]
fn what_is_left_over_in_a_schema_that_contains_itself_is_refused() {
    let why = refused(&json!({
        "properties": { "child": { "$ref": "#" } },
        "unevaluatedProperties": false
    }));
    assert!(why.contains("additionalProperties"), "{why}");
}

#[test]
fn a_long_chain_of_references_is_refused_before_it_is_compiled() {
    let chain = definitions(4_000, |n| match n {
        4_000 => json!({ "type": "string" }),
        _ => next(n),
    });
    let why = refused(&chain);
    assert!(why.contains("levels deep"), "{why}");
}

/// Also where the deep part is known already from a place further up.
#[test]
fn a_known_part_is_held_to_the_depth_of_each_place_that_names_it() {
    let mut deep = json!({ "$ref": "#/$defs/chain" });
    let mut chain = json!({ "type": "string" });
    for _ in 0..35 {
        deep = json!({ "allOf": [deep] });
        chain = json!({ "allOf": [chain] });
    }
    let once = json!({ "$ref": "#/$defs/chain", "$defs": { "chain": chain } });
    assert!(steps(&once).is_ok());
    let why = refused(&json!({
        "$ref": "#/$defs/chain",
        "$defs": { "chain": chain },
        "not": deep,
    }));
    assert!(why.contains("levels deep"), "{why}");
}

#[test]
fn a_schema_of_more_than_256_kb_is_refused() {
    let why = refused(&json!({ "description": "x".repeat(256 * 1024) }));
    assert!(why.contains("larger than 256 KB"), "{why}");
}

/// Each could be read in another way by the compile than by the count.
#[test]
fn a_reference_that_is_not_a_plain_path_is_refused() {
    for (schema, says) in [
        (json!({ "$ref": "#name" }), "plain path"),
        (
            json!({ "$ref": "#/%24defs/a", "$defs": { "a": {} } }),
            "plain path",
        ),
        (json!({ "$ref": "#/$defs/none" }), "names nothing"),
        (
            json!({ "$dynamicRef": "#name" }),
            "$dynamicRef is not accepted",
        ),
        (
            json!({ "$recursiveRef": "#" }),
            "$recursiveRef is not accepted",
        ),
        (
            json!({ "$defs": { "a": { "$id": "https://example.com/a" } } }),
            "$id is accepted only at the top",
        ),
        (
            json!({
                "$schema": "http://json-schema.org/draft-04/schema#",
                "definitions": { "a": { "id": "a" } }
            }),
            "id is accepted only at the top",
        ),
        (
            json!({
                "$defs": { "a": { "$schema": "http://json-schema.org/draft-04/schema#" } }
            }),
            "$schema is accepted only at the top",
        ),
    ] {
        let why = refused(&schema);
        assert!(why.contains(says), "{schema}: {why}");
    }
}

/// Definitions may be shared, and a property may bear a keyword's name.
#[test]
fn an_ordinary_schema_is_checked_as_before() {
    let schema = json!({
        "$id": "https://example.com/order",
        "type": "object",
        "required": ["to", "from"],
        "properties": {
            "to": { "$ref": "#/$defs/address" },
            "from": { "$ref": "#/$defs/address" },
            "copies": { "type": "array", "items": { "$ref": "#/$defs/address" } },
            "$ref": { "type": "string" },
            "$id": { "type": "string" },
            "id": { "type": "string" },
            "pattern": { "type": "string" }
        },
        "$defs": {
            "address": { "type": "string", "pattern": "^[a-z.]+@[a-z.]+$" }
        }
    });
    let good = json!({ "to": "ann@example.com", "from": "bob@example.com" });
    assert_eq!(check_tenant_value(&schema, &good), Ok(()));
    let bad = json!({ "to": "ann@example.com" });
    let Err(Unmet::Value(why)) = check_tenant_value(&schema, &bad) else {
        panic!("a missing field is not accepted");
    };
    assert!(why.contains("\"from\" is a required property"), "{why}");
}

#[test]
fn a_pattern_that_compiles_to_too_much_is_refused() {
    let schema = json!({ "type": "string", "pattern": "(\\w{1,1000}){1,1000}" });
    let checked = check_tenant_value(&schema, &json!("a"));
    assert!(matches!(&checked, Err(Unmet::Schema(_))), "{checked:?}");
}

#[test]
fn a_pattern_that_a_later_limit_refuses_is_told_and_still_accepted() {
    for (pattern, says) in [
        (r"^(?!.*\.\.)[a-z.]+$", "looks ahead or behind"),
        ("(?<=a)b", "looks ahead or behind"),
        (r"^(a|b)\1$", "a group before it"),
        (r"^\p{L}{20}$", "maxLength"),
    ] {
        for schema in [
            json!({ "properties": { "name": { "pattern": pattern } } }),
            json!({ "patternProperties": { (pattern): {} } }),
        ] {
            assert_eq!(schema_refusal("spec.input_schema", &schema), None);
            assert!(compile_tenant_schema(&schema).is_ok(), "{schema}");
            let why = later_refusal(&schema).expect("a later limit refuses it");
            assert!(why.contains(says), "{schema}: {why}");
        }
    }
    for schema in [
        json!({ "properties": { "name": { "pattern": "^[a-z]+$" } } }),
        json!({ "$defs": { "unused": { "pattern": "(?=a)" } } }),
        json!({ "properties": { "pattern": { "default": "(?=a)" } } }),
    ] {
        assert_eq!(later_refusal(&schema), None, "{schema}");
    }
}

#[test]
fn many_mismatches_are_told_in_a_bounded_text() {
    let numbers = json!({ "type": "array", "items": { "type": "integer" } });
    let Err(Unmet::Value(why)) = check_tenant_value(&numbers, &json!(vec!["x"; 50])) else {
        panic!("text is not a number");
    };
    assert_eq!(why.matches("is not of type").count(), 20, "{why}");
    assert!(
        why.starts_with("at /0: value is not of type \"integer\"; at /1: "),
        "{why}"
    );
    assert!(why.ends_with("; and more"), "{why}");

    let long = json!("é".repeat(1024 * 1024));
    let Err(Unmet::Value(why)) = check_tenant_value(&json!({ "type": "integer" }), &long) else {
        panic!("text is not a number");
    };
    assert_eq!(why, "value is not of type \"integer\"");
}

#[test]
fn a_value_too_large_for_its_schema_is_not_checked() {
    let fields: Map<String, Value> = (0..2_000)
        .map(|n| (format!("f{n}"), json!({ "type": "string" })))
        .collect();
    let schema = json!({ "type": "array", "items": { "properties": fields } });
    let large = json!(vec![1; 10_000]);
    let checked = check_tenant_value(&schema, &large);
    assert!(
        matches!(&checked, Err(Unmet::Value(why)) if why.contains("too large")),
        "{checked:?}"
    );
    assert_eq!(check_tenant_value(&schema, &json!([{ "f1": "a" }])), Ok(()));
}

#[test]
fn a_value_is_as_large_as_what_it_holds() {
    assert_eq!(extent(&json!(1)), 1);
    assert_eq!(extent(&json!([1, { "a": "b" }])), 4);
    assert_eq!(extent(&json!("x".repeat(1024))), 5);
}
