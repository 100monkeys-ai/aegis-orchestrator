// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Reading the manifest of a declared state (AEGIS ADR-157): a host state or
//! a provider state, from YAML into its type.
//!
//! A manifest that cannot be read is refused with the place of each problem
//! and what belongs there. No sentence repeats what the manifest holds, nor
//! the parser's own words: a place is a field the kind takes, an index, or a
//! line and a column. The kinds' own checks keep the same rule.

use serde::de::DeserializeOwned;
use serde_json::Value;

/// What a field of a manifest holds.
pub(crate) enum Holds {
    Text,
    Flag,
    List,
    /// A map whose every value is text.
    Texts,
    /// A map of these fields.
    Fields(&'static [Field]),
    /// A value the function accepts, and what it is in words.
    As(fn(&Value) -> bool, &'static str),
}

/// A field a manifest takes.
pub(crate) struct Field {
    pub name: &'static str,
    pub holds: Holds,
    pub required: bool,
}

impl Field {
    pub(crate) const fn needed(name: &'static str, holds: Holds) -> Self {
        Self {
            name,
            holds,
            required: true,
        }
    }

    pub(crate) const fn optional(name: &'static str, holds: Holds) -> Self {
        Self {
            name,
            holds,
            required: false,
        }
    }
}

/// The fields of a kind of manifest, and whether it refuses any other.
pub(crate) struct Shape {
    pub fields: &'static [Field],
    pub closed: bool,
}

/// The manifest `yaml` holds, or why it cannot be read.
pub(crate) fn read<T: DeserializeOwned>(yaml: &str, shape: &Shape) -> Result<T, String> {
    let value = yaml_value(yaml)?;
    <T as serde::Deserialize>::deserialize(&value).map_err(|_| {
        let mut problems = Vec::new();
        check("", &value, shape.fields, shape.closed, &mut problems);
        if problems.is_empty() {
            problems.push("the manifest does not have the shape of its kind".to_string());
        }
        problems.join("; ")
    })
}

/// The value `yaml` holds, or where it stops being YAML.
pub(crate) fn yaml_value(yaml: &str) -> Result<Value, String> {
    serde_yaml::from_str(yaml).map_err(|e| match e.location() {
        Some(at) => format!(
            "the manifest cannot be read as YAML, at line {}, column {}",
            at.line(),
            at.column()
        ),
        None => "the manifest cannot be read as YAML".to_string(),
    })
}

fn check(
    at: &str,
    value: &Value,
    fields: &'static [Field],
    closed: bool,
    problems: &mut Vec<String>,
) {
    let what = if at.is_empty() { "the manifest" } else { at };
    let takes: Vec<&str> = fields.iter().map(|f| f.name).collect();
    let takes = takes.join(", ");
    let Some(map) = value.as_object() else {
        problems.push(format!("{what} must be a map of {takes}"));
        return;
    };
    if closed && map.keys().any(|k| fields.iter().all(|f| f.name != k)) {
        problems.push(format!(
            "{what} has a field it does not take; it takes {takes}"
        ));
    }
    for field in fields {
        let at = if at.is_empty() {
            field.name.to_string()
        } else {
            format!("{at}.{}", field.name)
        };
        let Some(value) = map.get(field.name) else {
            if field.required {
                problems.push(format!("{at} is missing"));
            }
            continue;
        };
        match &field.holds {
            Holds::Text => {
                if !value.is_string() && (field.required || !value.is_null()) {
                    problems.push(format!("{at} must be text"));
                }
            }
            Holds::Flag => {
                if !value.is_boolean() {
                    problems.push(format!("{at} must be true or false"));
                }
            }
            Holds::List => {
                if !value.is_array() {
                    problems.push(format!("{at} must be a list"));
                }
            }
            Holds::Texts => match value.as_object() {
                None => problems.push(format!("{at} must be a map of names to text")),
                Some(map) => {
                    if let Some(which) = unfit(map, |_, value| value.is_string()) {
                        problems.push(format!(
                            "{at}: each value must be text, a number in quotes ({which})"
                        ));
                    }
                }
            },
            Holds::Fields(fields) => check(&at, value, fields, closed, problems),
            Holds::As(accepts, what) => {
                if !accepts(value) {
                    problems.push(format!("{at} must be {what}"));
                }
            }
        }
    }
}

/// Which entries of a map are not `fit`, by their numbers, or none when each
/// is: a map's order in the file is not kept, so they count by name.
pub(crate) fn unfit<'a, V: 'a>(
    map: impl IntoIterator<Item = (&'a String, &'a V)>,
    fit: impl Fn(&str, &V) -> bool,
) -> Option<String> {
    let mut entries: Vec<(&String, &V)> = map.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut numbers = Vec::new();
    for (i, (name, value)) in entries.iter().enumerate() {
        if !fit(name, value) {
            numbers.push((i + 1).to_string());
        }
    }
    (!numbers.is_empty()).then(|| {
        format!(
            "wrong: entry {} of {}, counted in alphabetical order of the names",
            numbers.join(" and "),
            entries.len()
        )
    })
}
