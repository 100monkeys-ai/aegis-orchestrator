// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A configuration layer: its schema, and a change of a part of it
//!
//! A layer (ADR-060) holds the settings it sets and no others. Layers are
//! merged block by block, and a list is replaced whole. So in a layer's schema
//! no field of a block is required, and a list's entry keeps what it needs.
//!
//! The schema is derived from the types a node reads its configuration with.
//! It names every field: a node passes over a name it does not know without a
//! word, so here such a name is a fault. It points nowhere else (no `$ref`),
//! so a form can be made from it as it stands.
//!
//! It knows each field alone. What one field asks of another is checked by a
//! node when it starts (`NodeConfigManifest::apply_stored_layer`).

use std::sync::LazyLock;

use schemars::gen::SchemaGenerator;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::domain::cluster::ConfigType;
use crate::domain::node_config::NodeConfigSpec;
use crate::domain::runtime_registry::RegistryManifest;
use crate::domain::tenant_schema::findings;

#[cfg(test)]
mod tests;

struct LayerSchema {
    schema: Value,
    compiled: jsonschema::Validator,
}

impl LayerSchema {
    fn of(schema: Value) -> Self {
        let compiled = jsonschema::validator_for(&schema).expect("the schema of a layer compiles");
        Self { schema, compiled }
    }
}

static AEGIS_CONFIG: LazyLock<LayerSchema> =
    LazyLock::new(|| LayerSchema::of(part_of::<NodeConfigSpec>()));

/// A registry's layer holds the registry under one of the two names a node
/// looks for it by (`StandardRuntimeRegistry::from_merged_config`).
static RUNTIME_REGISTRY: LazyLock<LayerSchema> = LazyLock::new(|| {
    let registry = part_of::<RegistryManifest>();
    let mut other_name = registry.clone();
    other_name["description"] =
        json!("The registry under its other name, read only where there is no `runtime-registry`.");
    LayerSchema::of(json!({
        "type": "object",
        "properties": { "runtime-registry": registry, "runtime": other_name },
        "additionalProperties": false,
    }))
});

fn of(config_type: &ConfigType) -> &'static LayerSchema {
    match config_type {
        ConfigType::AegisConfig => &AEGIS_CONFIG,
        ConfigType::RuntimeRegistry => &RUNTIME_REGISTRY,
    }
}

/// The JSON Schema of a layer of `config_type`.
pub fn schema(config_type: &ConfigType) -> &'static Value {
    &of(config_type).schema
}

/// Whether `layer` fits its schema, or each place where it does not. What
/// stands there is not repeated: a layer may hold a credential.
pub fn check(config_type: &ConfigType, layer: &Value) -> Result<(), Vec<String>> {
    let faults = findings(&of(config_type).compiled, layer);
    if faults.is_empty() {
        Ok(())
    } else {
        Err(faults)
    }
}

/// A change of some fields of a layer; every other field stays as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LayerChange {
    /// The fields it sets.
    pub set: Vec<FieldChange>,
    /// The fields it takes out of the layer, so that the layer under it holds.
    pub unset: Vec<Vec<String>>,
}

/// A field and its new value.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldChange {
    /// The names that lead to it. A name may hold a dot, as a version does.
    pub path: Vec<String>,
    pub value: Value,
}

impl LayerChange {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.unset.is_empty()
    }

    /// `layer` with the change made, or why it cannot be.
    pub fn applied_to(&self, layer: &Value) -> Result<Value, String> {
        let mut changed = layer.clone();
        for path in &self.unset {
            if path.is_empty() {
                return Err(NO_FIELD.to_string());
            }
            take_out(&mut changed, path);
        }
        for FieldChange { path, value } in &self.set {
            let Some((field, blocks)) = path.split_last() else {
                return Err(NO_FIELD.to_string());
            };
            let mut at = &mut changed;
            for name in blocks {
                at = block(at, path)?.entry(name.clone()).or_insert(Value::Null);
            }
            block(at, path)?.insert(field.clone(), value.clone());
        }
        Ok(changed)
    }
}

const NO_FIELD: &str = "a path must name a field";

/// The fields of the block `at`, which is made when there is none.
fn block<'a>(at: &'a mut Value, path: &[String]) -> Result<&'a mut Map<String, Value>, String> {
    if at.is_null() {
        *at = Value::Object(Map::new());
    }
    at.as_object_mut().ok_or_else(|| {
        format!(
            "/{} leads through a value that has no fields",
            path.join("/")
        )
    })
}

/// Take the field at `path` out of `layer`, and each block that is empty
/// without it: an empty block would switch an optional one on.
fn take_out(layer: &mut Value, path: &[String]) {
    let (Some(fields), Some((name, rest))) = (layer.as_object_mut(), path.split_first()) else {
        return;
    };
    if rest.is_empty() {
        fields.remove(name);
        return;
    }
    let Some(inner) = fields.get_mut(name) else {
        return;
    };
    let had_fields = has_fields(inner);
    take_out(inner, rest);
    if had_fields && !has_fields(inner) {
        fields.remove(name);
    }
}

fn has_fields(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| !fields.is_empty())
}

/// The schema of a part of a `T`.
fn part_of<T: JsonSchema>() -> Value {
    let root = SchemaGenerator::default().into_root_schema_for::<T>();
    let root = serde_json::to_value(root).expect("a schema is JSON");
    let definitions = root
        .get("definitions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    written_out(&root, &definitions, true)
}

/// `schema` with each type it names written out in its place (no type of the
/// configuration holds itself), and
///
/// - a field nobody reads refused in every block;
/// - with `part`, no field of a block required, down to the next list or
///   choice;
/// - a number's most, which the derivation leaves to its `format`;
/// - a block or a word that may be null, and a choice of words, each as one
///   schema, so that a fault within it is told by its own place.
fn written_out(schema: &Value, definitions: &Map<String, Value>, part: bool) -> Value {
    let Some(own) = schema.as_object() else {
        return schema.clone();
    };
    let mut own = own.clone();
    let mut out = Map::new();
    if let Some(Value::String(reference)) = own.remove("$ref") {
        let name = reference.trim_start_matches("#/definitions/");
        out = fields_of(written_out(&definitions[name], definitions, part));
    } else if let Some(only) = the_only(own.get("allOf")).cloned() {
        own.remove("allOf");
        out = fields_of(written_out(&only, definitions, part));
    } else if let Some(inner) = the_one_or_null(own.get("anyOf")).cloned() {
        own.remove("anyOf");
        out = or_null(fields_of(written_out(&inner, definitions, part)));
    }

    let is_block = own.contains_key("properties") && !own.contains_key("additionalProperties");
    for (keyword, value) in own {
        let value = match (keyword.as_str(), value) {
            ("$schema" | "definitions", _) => continue,
            ("required", _) if part => continue,
            ("properties", Value::Object(fields)) => Value::Object(
                fields
                    .iter()
                    .map(|(name, field)| (name.clone(), written_out(field, definitions, part)))
                    .collect(),
            ),
            ("additionalProperties", value) => written_out(&value, definitions, part),
            ("items" | "oneOf" | "anyOf" | "allOf", Value::Array(schemas)) => Value::Array(
                schemas
                    .iter()
                    .map(|schema| written_out(schema, definitions, false))
                    .collect(),
            ),
            ("items", value) => written_out(&value, definitions, false),
            (_, value) => value,
        };
        out.insert(keyword, value);
    }
    if is_block {
        out.insert("additionalProperties".to_string(), Value::Bool(false));
    }
    if let Some(words) = words_of(out.get("oneOf")) {
        out.remove("oneOf");
        out.insert("type".to_string(), json!("string"));
        out.insert("enum".to_string(), Value::Array(words));
    }
    let most = match out.get("format").and_then(Value::as_str) {
        Some("uint8") => Some(u64::from(u8::MAX)),
        Some("uint16") => Some(u64::from(u16::MAX)),
        Some("uint32") => Some(u64::from(u32::MAX)),
        _ => None,
    };
    if let Some(most) = most {
        out.entry("maximum").or_insert(json!(most));
    }
    Value::Object(out)
}

/// The keywords of a schema; the schema that admits everything has none.
fn fields_of(schema: Value) -> Map<String, Value> {
    match schema {
        Value::Object(keywords) => keywords,
        _ => Map::new(),
    }
}

fn the_only(schemas: Option<&Value>) -> Option<&Value> {
    match schemas?.as_array()?.as_slice() {
        [only] => Some(only),
        _ => None,
    }
}

/// The one schema beside `null`, as an `Option` of a named type is derived.
fn the_one_or_null(schemas: Option<&Value>) -> Option<&Value> {
    match schemas?.as_array()?.as_slice() {
        [inner, null] if *null == json!({ "type": "null" }) => Some(inner),
        _ => None,
    }
}

fn or_null(mut schema: Map<String, Value>) -> Map<String, Value> {
    match schema.get_mut("type") {
        Some(Value::Array(types)) => {
            if !types.contains(&json!("null")) {
                types.push(json!("null"));
            }
        }
        Some(one) => *one = json!([one.clone(), "null"]),
        None => {
            for choices in ["oneOf", "anyOf"] {
                if let Some(Value::Array(choices)) = schema.get_mut(choices) {
                    choices.push(json!({ "type": "null" }));
                }
            }
        }
    }
    if let Some(Value::Array(words)) = schema.get_mut("enum") {
        words.push(Value::Null);
    }
    schema
}

/// The words of a choice that is one of words alone: a described word is
/// derived as a schema of its own.
fn words_of(choices: Option<&Value>) -> Option<Vec<Value>> {
    let mut words = Vec::new();
    for choice in choices?.as_array()? {
        if choice.get("type") != Some(&json!("string")) {
            return None;
        }
        words.extend(choice.get("enum")?.as_array()?.iter().cloned());
    }
    Some(words)
}
