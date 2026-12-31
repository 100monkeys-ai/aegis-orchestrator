// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # How much work a tenant's JSON Schema may ask for
//!
//! A schema is short to write and can be long to check: a definition that
//! names the next one twice doubles the work at each level, a definition that
//! names itself for the same value never comes to an end, and a compile goes
//! one level deeper for each reference it follows. [`steps`] counts that work
//! before anything is compiled and refuses a schema that asks for too much. The
//! count itself looks at each part of the schema once for each place that is
//! referred to.
//!
//! A schema may contain itself where it goes down into the value, as a tree of
//! folders does. How much work that is depends on the value, so [`work`] goes
//! through the two together before a check does.
//!
//! It resolves a reference as the compile does, so a reference that could be
//! read in another way (an anchor, a percent-encoded path, a path below a
//! nested `$id`) is refused rather than guessed at.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::schema_patterns::refusal;
use super::schema_reference::first_external_reference;

/// The longest schema, written as JSON.
const MOST_BYTES: usize = 256 * 1024;

/// The most steps one check of a schema may take for one value.
pub const MOST_STEPS: u64 = 10_000;

/// The most levels a schema may go down, its references followed.
const DEEPEST: usize = 128;

/// The steps a text pattern counts as: it is compiled on its own.
const STEPS_OF_A_PATTERN: u64 = 200;

/// How often the parts beside an `unevaluated…` keyword are checked again to
/// learn what they covered, itself included.
const TIMES_UNEVALUATED: u64 = 4;

/// The most levels a schema that contains itself may take in its compile or in
/// a check. The stack of a check is made for it (`tenant_schema`).
const DEEPEST_ROUND: usize = 1_024;

/// The most pairs of a part and a value that [`work`] looks at.
const MOST_PAIRS: u64 = 1_000_000;

/// Up to this many items are compared each with each to find two alike.
const COMPARED_IN_PAIRS: u64 = 16;

/// The steps one check of `schema` takes for one value, its references
/// followed. The refusal is a sentence for the schema's author.
pub fn steps(schema: &Value) -> Result<u64, String> {
    count(schema).map(|(steps, _)| steps)
}

/// The most steps a check of `value` by `schema` takes; [`u64::MAX`] when they
/// are too many to be counted. The refusal is the one of [`steps`].
pub fn work(schema: &Value, value: &Value) -> Result<u64, String> {
    let (steps, goes_round) = count(schema)?;
    if !goes_round {
        return Ok(steps.saturating_mul(extent(value)));
    }
    let mut walk = Walk {
        schema,
        known: HashMap::new(),
        pairs: 0,
    };
    let Some(cost) = walk.cost(schema, value, 1) else {
        return Ok(u64::MAX);
    };
    // The check looks for each reference among those it is inside of.
    Ok(cost.steps.saturating_mul(1 + cost.levels as u64 / 100))
}

/// Whether a check by `schema` may match a text pattern.
pub fn has_patterns(schema: &Value) -> bool {
    !patterns_of(schema).is_empty()
}

/// Why a later limit refuses a text pattern of `schema`, which is accepted
/// today; `None` when it refuses none. It tells nothing of the pattern's text.
pub fn later_refusal(schema: &Value) -> Option<&'static str> {
    patterns_of(schema).into_iter().find_map(refusal)
}

/// The patterns a check may match: those in the parts it goes on to.
fn patterns_of(schema: &Value) -> Vec<&str> {
    let mut patterns = Vec::new();
    let mut seen = HashSet::new();
    let mut open = vec![schema];
    while let Some(part) = open.pop() {
        let Value::Object(keywords) = part else {
            continue;
        };
        if !seen.insert(std::ptr::from_ref(part)) {
            continue;
        }
        for (keyword, value) in keywords {
            match (keyword.as_str(), value) {
                ("pattern", Value::String(pattern)) => patterns.push(pattern.as_str()),
                ("patternProperties", Value::Object(all)) => {
                    patterns.extend(all.keys().map(String::as_str));
                }
                _ => {}
            }
        }
        open.extend(parts(schema, keywords).map(|(_, below)| below));
    }
    patterns
}

/// The steps for one value, and whether the schema contains itself.
fn count(schema: &Value) -> Result<(u64, bool), String> {
    let bytes = serde_json::to_vec(schema).map_or(usize::MAX, |text| text.len());
    if bytes > MOST_BYTES {
        return Err(format!(
            "the schema is larger than {} KB",
            MOST_BYTES / 1024
        ));
    }
    if let Some((at, reference)) = first_external_reference(schema) {
        return Err(format!(
            "the reference at {at} names {reference:?}, which is outside the schema; only a local \
             reference (one starting with #) is allowed, and nothing outside the schema is \
             fetched or read"
        ));
    }
    let dialect = schema.get("$schema");
    let mut count = Count {
        schema,
        dialect,
        // Only draft 4 gives a part its own base with `id`.
        id_is_a_base: dialect
            .and_then(Value::as_str)
            .is_some_and(|dialect| dialect.contains("draft-04")),
        known: HashMap::new(),
        open: vec![""],
        goes_round: false,
        looks_for_the_rest: false,
    };
    let whole = count.part(schema, 1)?;
    if whole.steps > MOST_STEPS {
        return Err(format!(
            "with its references followed, one check of the schema takes more than {MOST_STEPS} \
             steps; name fewer definitions, or name them fewer times"
        ));
    }
    if count.goes_round {
        count.admit_round()?;
    }
    Ok((whole.steps, count.goes_round))
}

/// What a part of a schema costs, its references followed: its steps, and how
/// many levels it goes down, itself included.
#[derive(Debug, Clone, Copy)]
struct Cost {
    steps: u64,
    levels: usize,
}

impl Cost {
    const NOTHING: Self = Self {
        steps: 0,
        levels: 0,
    };

    fn add(&mut self, below: Self) {
        self.add_beside(Self {
            levels: below.levels + 1,
            ..below
        });
    }

    fn add_beside(&mut self, other: Self) {
        self.steps = self.steps.saturating_add(other.steps);
        self.levels = self.levels.max(other.levels);
    }
}

struct Count<'s> {
    schema: &'s Value,
    dialect: Option<&'s Value>,
    id_is_a_base: bool,
    /// What each path that was referred to costs.
    known: HashMap<&'s str, Cost>,
    /// The paths being counted now, the whole schema first.
    open: Vec<&'s str>,
    /// Whether a path was named inside itself.
    goes_round: bool,
    /// Whether an `unevaluated…` keyword stands in it.
    looks_for_the_rest: bool,
}

impl<'s> Count<'s> {
    fn part(&mut self, part: &'s Value, level: usize) -> Result<Cost, String> {
        if level > DEEPEST {
            return Err(too_deep());
        }
        let mut cost = Cost {
            steps: 1,
            levels: 1,
        };
        match part {
            Value::Object(keywords) => {
                for (keyword, value) in keywords {
                    cost.add(self.part(value, level + 1)?);
                    cost.add(self.keyword(keyword, value, level)?);
                }
                if keywords.contains_key("unevaluatedProperties")
                    || keywords.contains_key("unevaluatedItems")
                {
                    self.looks_for_the_rest = true;
                    cost.steps = cost.steps.saturating_mul(TIMES_UNEVALUATED);
                }
            }
            Value::Array(parts) => {
                for value in parts {
                    cost.add(self.part(value, level + 1)?);
                }
            }
            _ => {}
        }
        Ok(cost)
    }

    /// What `keyword` costs beside the parts of its value.
    fn keyword(&mut self, keyword: &str, value: &'s Value, level: usize) -> Result<Cost, String> {
        let patterns = |count: usize| Cost {
            steps: STEPS_OF_A_PATTERN.saturating_mul(count as u64),
            levels: 0,
        };
        let Some(text) = value.as_str() else {
            return Ok(match (keyword, value) {
                ("patternProperties", Value::Object(properties)) => patterns(properties.len()),
                _ => Cost::NOTHING,
            });
        };
        let nested = level > 1;
        match keyword {
            "$ref" => self.reference(text, level + 1),
            "$dynamicRef" | "$recursiveRef" => Err(format!(
                "{keyword} is not accepted; name the definition with $ref"
            )),
            "$id" if nested => Err(own_base(keyword)),
            "id" if nested && self.id_is_a_base => Err(own_base(keyword)),
            "$schema" if nested && Some(value) != self.dialect => Err(own_base(keyword)),
            "pattern" => Ok(patterns(1)),
            _ => Ok(Cost::NOTHING),
        }
    }

    /// What `reference` names, counted once and then known. `level` is the
    /// level its target would stand at in place of the reference.
    fn reference(&mut self, reference: &'s str, level: usize) -> Result<Cost, String> {
        let path = reference
            .strip_prefix('#')
            .filter(|path| path.is_empty() || path.starts_with('/'))
            .filter(|path| !path.contains('%'))
            .ok_or_else(|| {
                format!(
                    "the reference {reference:?} is not a plain path inside the schema; write it \
                     like \"#/$defs/name\""
                )
            })?;
        if self.open.contains(&path) {
            self.goes_round = true;
            return Ok(Cost {
                steps: 1,
                levels: 1,
            });
        }
        if let Some(known) = self.known.get(path) {
            return if level + known.levels > DEEPEST + 1 {
                Err(too_deep())
            } else {
                Ok(*known)
            };
        }
        let target = self
            .schema
            .pointer(path)
            .ok_or_else(|| format!("the reference {reference:?} names nothing in the schema"))?;
        self.open.push(path);
        let cost = self.part(target, level)?;
        self.open.pop();
        self.known.insert(path, cost);
        Ok(cost)
    }

    /// Whether a schema that contains itself comes to an end, and not too deep.
    fn admit_round(&self) -> Result<(), String> {
        if self.looks_for_the_rest {
            return Err(
                "the schema contains itself and uses unevaluatedProperties or unevaluatedItems, \
                 which are not accepted together; use additionalProperties, or items"
                    .to_string(),
            );
        }
        // Wherever a compile begins, it is inside each definition once at most.
        if (self.known.len() + 1).saturating_mul(levels(self.schema)) > DEEPEST_ROUND {
            return Err(
                "the schema contains itself and has too many definitions, or too deep ones; name \
                 fewer"
                    .to_string(),
            );
        }
        let mut ended = HashMap::new();
        comes_to_an_end(self.schema, self.schema, &mut ended)?;
        for path in self.known.keys() {
            if let Some(target) = self.schema.pointer(path) {
                comes_to_an_end(self.schema, target, &mut ended)?;
            }
        }
        Ok(())
    }
}

/// How many levels `value` has, with no reference followed.
fn levels(value: &Value) -> usize {
    1 + match value {
        Value::Array(items) => items.iter().map(levels).max().unwrap_or(0),
        Value::Object(fields) => fields.values().map(levels).max().unwrap_or(0),
        _ => 0,
    }
}

/// Which values a part of a schema is for, seen from the value of the schema.
enum For<'s> {
    /// The same value.
    Itself,
    Field(&'s str),
    /// Each field, but for these.
    Fields(Option<&'s Map<String, Value>>),
    /// The name of each field.
    Names,
    Item(usize),
    Items,
}

/// The parts of a schema that a check goes on to, each with what it is for.
fn parts<'s>(
    schema: &'s Value,
    keywords: &'s Map<String, Value>,
) -> impl Iterator<Item = (For<'s>, &'s Value)> {
    let mut parts = Vec::new();
    for (keyword, value) in keywords {
        match (keyword.as_str(), value) {
            ("$ref", Value::String(reference)) => {
                let target = reference
                    .strip_prefix('#')
                    .and_then(|path| schema.pointer(path));
                parts.extend(target.map(|target| (For::Itself, target)));
            }
            ("not" | "if" | "then" | "else", _) => parts.push((For::Itself, value)),
            ("allOf" | "anyOf" | "oneOf", Value::Array(all)) => {
                parts.extend(all.iter().map(|part| (For::Itself, part)));
            }
            ("dependentSchemas" | "dependencies", Value::Object(all)) => {
                parts.extend(all.values().map(|part| (For::Itself, part)));
            }
            ("properties", Value::Object(all)) => {
                parts.extend(all.iter().map(|(name, part)| (For::Field(name), part)));
            }
            ("patternProperties", Value::Object(all)) => {
                parts.extend(all.values().map(|part| (For::Fields(None), part)));
            }
            ("additionalProperties", _) => {
                let named = keywords.get("properties").and_then(Value::as_object);
                parts.push((For::Fields(named), value));
            }
            ("unevaluatedProperties", _) => parts.push((For::Fields(None), value)),
            ("propertyNames", _) => parts.push((For::Names, value)),
            ("items" | "prefixItems", Value::Array(all)) => {
                for (at, part) in all.iter().enumerate() {
                    parts.push((For::Item(at), part));
                }
            }
            ("items" | "additionalItems" | "contains" | "unevaluatedItems", _) => {
                parts.push((For::Items, value));
            }
            _ => {}
        }
    }
    parts.into_iter()
}

/// Refuse a part that names itself again for the same value. `ended` holds the
/// parts looked at, and whether each is done.
fn comes_to_an_end<'s>(
    schema: &'s Value,
    part: &'s Value,
    ended: &mut HashMap<*const Value, bool>,
) -> Result<(), String> {
    let Value::Object(keywords) = part else {
        return Ok(());
    };
    let key = std::ptr::from_ref(part);
    match ended.insert(key, false) {
        Some(false) => {
            return Err(
                "a part of the schema names itself again for the same value, so a check would \
                 never end; a schema may contain itself only below properties or items"
                    .to_string(),
            );
        }
        Some(true) => {}
        None => {
            for (whose, below) in parts(schema, keywords) {
                if matches!(whose, For::Itself) {
                    comes_to_an_end(schema, below, ended)?;
                }
            }
        }
    }
    ended.insert(key, true);
    Ok(())
}

/// Goes through a schema that contains itself and a value as a check does.
struct Walk<'s> {
    schema: &'s Value,
    /// What each part costs for each array or object it was seen with.
    known: HashMap<(*const Value, *const Value), Cost>,
    pairs: u64,
}

impl<'s> Walk<'s> {
    /// Count `pairs` more as looked at; `None` when they are too many.
    fn spend(&mut self, pairs: u64) -> Option<()> {
        self.pairs = self.pairs.saturating_add(pairs);
        (self.pairs <= MOST_PAIRS).then_some(())
    }

    /// What a check of `value` by `part` costs, begun at `level`; `None` when it
    /// goes too deep or is too much to be counted.
    fn cost(&mut self, part: &'s Value, value: &'s Value, level: usize) -> Option<Cost> {
        self.spend(1)?;
        if level > DEEPEST_ROUND {
            return None;
        }
        let mut cost = Cost {
            steps: 1,
            levels: 1,
        };
        let Value::Object(keywords) = part else {
            return Some(cost);
        };
        let key = (std::ptr::from_ref(part), std::ptr::from_ref(value));
        let holds_values = value.is_array() || value.is_object();
        if holds_values {
            if let Some(known) = self.known.get(&key) {
                // It was reached by another way, which may have been shorter.
                return (level + known.levels <= DEEPEST_ROUND + 1).then_some(*known);
            }
        }
        cost.steps = self.own_steps(keywords, value)?;
        for (whose, below) in parts(self.schema, keywords) {
            cost.add(self.cost_below(&whose, below, value, level + 1)?);
        }
        if holds_values {
            self.known.insert(key, cost);
        }
        Some(cost)
    }

    fn cost_below(
        &mut self,
        whose: &For<'s>,
        part: &'s Value,
        value: &'s Value,
        level: usize,
    ) -> Option<Cost> {
        /// Stands for a field's name, whose length is counted beside it.
        static A_NAME: Value = Value::Null;

        let mut cost = Cost::NOTHING;
        match (whose, value) {
            (For::Itself, _) => cost = self.cost(part, value, level)?,
            (For::Field(name), Value::Object(fields)) => {
                if let Some(field) = fields.get(*name) {
                    cost = self.cost(part, field, level)?;
                }
            }
            (For::Fields(but_for), Value::Object(fields)) => {
                self.spend(fields.len() as u64)?;
                cost.steps = fields.len() as u64;
                for (name, field) in fields {
                    if !but_for.is_some_and(|named| named.contains_key(name)) {
                        cost.add_beside(self.cost(part, field, level)?);
                    }
                }
            }
            (For::Names, Value::Object(fields)) => {
                self.spend(fields.len() as u64)?;
                cost = self.cost(part, &A_NAME, level)?;
                cost.steps = cost.steps.saturating_mul(of_names(fields));
            }
            (For::Item(at), Value::Array(items)) => {
                if let Some(item) = items.get(*at) {
                    cost = self.cost(part, item, level)?;
                }
            }
            (For::Items, Value::Array(items)) => {
                for item in items {
                    cost.add_beside(self.cost(part, item, level)?);
                }
            }
            _ => {}
        }
        Some(cost)
    }

    /// The steps of the keywords that go on to no other part.
    fn own_steps(&mut self, keywords: &Map<String, Value>, value: &Value) -> Option<u64> {
        let mut steps: u64 = 1;
        for (keyword, says) in keywords {
            let more = match (keyword.as_str(), says) {
                ("pattern", _) => STEPS_OF_A_PATTERN,
                ("patternProperties", Value::Object(patterns)) => {
                    let names = value.as_object().map_or(0, of_names);
                    STEPS_OF_A_PATTERN
                        .saturating_mul(patterns.len() as u64)
                        .saturating_mul(names)
                }
                ("uniqueItems", _) if value.is_array() => {
                    let items = extent(value);
                    self.spend(items)?;
                    items.saturating_mul(COMPARED_IN_PAIRS)
                }
                ("enum" | "const" | "type" | "required" | "dependentRequired", _) => {
                    let named = extent(says);
                    self.spend(named)?;
                    named
                }
                _ => 0,
            };
            steps = steps.saturating_add(more);
        }
        let length = value.as_str().map_or(0, of_text);
        Some(steps.saturating_mul(1 + length))
    }
}

fn too_deep() -> String {
    format!("with its references followed, the schema goes more than {DEEPEST} levels deep")
}

fn own_base(keyword: &str) -> String {
    format!("{keyword} is accepted only at the top of the schema")
}

/// How large `value` is for a check: each value in it, and its text by length.
pub fn extent(value: &Value) -> u64 {
    1 + match value {
        Value::String(text) => of_text(text),
        Value::Array(items) => items.iter().map(extent).sum(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| of_text(name) + extent(value))
            .sum(),
        _ => 0,
    }
}

/// What the length of a text adds to its extent.
fn of_text(text: &str) -> u64 {
    (text.len() / 256) as u64
}

/// The extent of the names of `fields`.
fn of_names(fields: &Map<String, Value>) -> u64 {
    fields.keys().map(|name| 1 + of_text(name)).sum()
}

#[cfg(test)]
#[path = "schema_limits_tests.rs"]
mod tests;
