// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The shown form of a tool call's arguments (AEGIS ADR-131 U40): what the
//! execution's log, the trajectory stored on a try and the server's log keep
//! of them. The tool itself is given the arguments as the model wrote them.
//!
//! A tool marks an argument as a secret or as an address (U40b). Of a secret,
//! text is replaced by `[REDACTED]`; an address is kept by the rule of
//! [`RedactedUrl`]; every other argument is kept as written (U40a).

use serde_json::{Map, Value};

use crate::domain::secrets::RedactedUrl;

/// What stands in the place of a secret's text.
pub const NOT_SHOWN: &str = "[REDACTED]";

/// How deep a listed schema is read for marks. A schema is its server's own
/// text, so the reading is bounded.
const MAX_SCHEMA_DEPTH: usize = 16;

/// The most marks read from one listed schema.
const MAX_SCHEMA_MARKS: usize = 256;

/// The most argument names one log line carries, and the most characters of
/// each (U40d): the names are the model's own text.
const MAX_LOGGED_NAMES: usize = 64;
const MAX_LOGGED_NAME_CHARS: usize = 64;

/// What a tool says of one of its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Its text is not kept.
    Secret,
    /// It is kept by the rule of [`RedactedUrl`].
    Address,
}

/// One step on the way to a marked argument.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// The member of this name.
    Name(String),
    /// Every item of an array.
    Each,
}

/// The built-in tools' marks (U40b): the tool, the argument's place, and the
/// mark. A place is names joined by `.`; `name[]` is every item of the array
/// `name`.
const BUILT_IN: &[(&str, &str, Mark)] = &[
    ("cmd.run", "stdin", Mark::Secret),
    ("aegis.secret.write", "value", Mark::Secret),
    ("aegis.secret.write", "sealed_value", Mark::Secret),
    ("aegis.git.clone", "repo_url", Mark::Address),
    ("web.fetch", "url", Mark::Address),
    ("aegis.identity.issuer.put", "jwks_url", Mark::Address),
    ("aegis.edge.daemon.release", "release.url", Mark::Address),
    ("aegis.edge.spoke.bootstrap", "release.url", Mark::Address),
    ("aegis.task.execute", "repositories[].url", Mark::Address),
    ("aegis.agent.generate", "repositories[].url", Mark::Address),
    ("aegis.execute.intent", "repositories[].url", Mark::Address),
    (
        "aegis.workflow.generate",
        "repositories[].url",
        Mark::Address,
    ),
    ("aegis.workflow.run", "repositories[].url", Mark::Address),
];

fn place(written: &str) -> Vec<Step> {
    let mut steps = Vec::new();
    for segment in written.split('.') {
        match segment.strip_suffix("[]") {
            Some(name) => {
                steps.push(Step::Name(name.to_string()));
                steps.push(Step::Each);
            }
            None => steps.push(Step::Name(segment.to_string())),
        }
    }
    steps
}

/// The marks of one tool's arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArgumentMarks(Vec<(Vec<Step>, Mark)>);

impl ArgumentMarks {
    /// The marks the orchestrator's own table holds for `tool` (U40b).
    pub fn built_in(tool: &str) -> Self {
        Self(
            BUILT_IN
                .iter()
                .filter(|(name, _, _)| *name == tool)
                .map(|(_, written, mark)| (place(written), *mark))
                .collect(),
        )
    }

    /// The marks a listed input schema carries (U40b): an argument is a
    /// secret where its schema says `writeOnly: true` or `format: password`,
    /// unless the schema gives it a fixed list of values (`enum` or `const`).
    /// Read through `properties` and `items`, to a bounded depth and count.
    pub fn of_schema(schema: &Value) -> Self {
        let mut marks = Vec::new();
        read_schema(schema, &mut Vec::new(), &mut marks);
        Self(marks)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// These marks and `other`'s.
    pub fn and(mut self, other: &Self) -> Self {
        self.0.extend(other.0.iter().cloned());
        self
    }

    /// `arguments` in their shown form (U40a).
    pub fn shown(&self, arguments: &Value) -> Value {
        let mut shown = arguments.clone();
        for (steps, mark) in &self.0 {
            show_at(&mut shown, steps, *mark);
        }
        shown
    }
}

fn says_secret(schema: &Map<String, Value>) -> bool {
    let marked = schema.get("writeOnly") == Some(&Value::Bool(true))
        || schema.get("format").and_then(Value::as_str) == Some("password");
    marked && !schema.contains_key("enum") && !schema.contains_key("const")
}

fn read_schema(schema: &Value, at: &mut Vec<Step>, marks: &mut Vec<(Vec<Step>, Mark)>) {
    if at.len() > MAX_SCHEMA_DEPTH || marks.len() >= MAX_SCHEMA_MARKS {
        return;
    }
    let Some(schema) = schema.as_object() else {
        return;
    };
    // The schema's own top is the whole of the arguments, never one of them.
    if !at.is_empty() && says_secret(schema) {
        marks.push((at.clone(), Mark::Secret));
        return;
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            at.push(Step::Name(name.clone()));
            read_schema(property, at, marks);
            at.pop();
        }
    }
    if let Some(items) = schema.get("items") {
        at.push(Step::Each);
        read_schema(items, at, marks);
        at.pop();
    }
}

fn show_at(value: &mut Value, steps: &[Step], mark: Mark) {
    match steps.split_first() {
        None => match mark {
            Mark::Secret => without_text(value),
            Mark::Address => {
                if let Value::String(text) = value {
                    *text = RedactedUrl::new(text).as_str().to_string();
                }
            }
        },
        Some((Step::Name(name), rest)) => {
            if let Some(inner) = value.as_object_mut().and_then(|map| map.get_mut(name)) {
                show_at(inner, rest, mark);
            }
        }
        Some((Step::Each, rest)) => {
            if let Some(items) = value.as_array_mut() {
                for item in items {
                    show_at(item, rest, mark);
                }
            }
        }
    }
}

/// Replace every text in `value` by [`NOT_SHOWN`]. Only text is replaced
/// (U40a (1)): a number, `true`, `false` and `null` stay, and so do the names
/// of an object's members.
fn without_text(value: &mut Value) {
    match value {
        Value::String(text) => *text = NOT_SHOWN.to_string(),
        Value::Array(items) => items.iter_mut().for_each(without_text),
        Value::Object(map) => map.values_mut().for_each(without_text),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// What the log line of a call carries of its arguments (U40d): for each, its
/// name and the size in bytes of its value, as a JSON object. No value.
///
/// A text's size is its own bytes; any other value's is that of its JSON.
/// Arguments that are not an object are one entry named `arguments`. Past
/// [`MAX_LOGGED_NAMES`] names the rest are counted under `more_arguments`.
pub fn argument_sizes(arguments: &Value) -> String {
    fn size(value: &Value) -> usize {
        match value {
            Value::String(text) => text.len(),
            other => other.to_string().len(),
        }
    }
    let mut sizes = Map::new();
    match arguments.as_object() {
        Some(map) => {
            for (name, value) in map.iter().take(MAX_LOGGED_NAMES) {
                let name: String = name.chars().take(MAX_LOGGED_NAME_CHARS).collect();
                sizes.insert(name, Value::from(size(value)));
            }
            if map.len() > MAX_LOGGED_NAMES {
                sizes.insert(
                    "more_arguments".to_string(),
                    Value::from(map.len() - MAX_LOGGED_NAMES),
                );
            }
        }
        None => {
            sizes.insert("arguments".to_string(), Value::from(size(arguments)));
        }
    }
    Value::Object(sizes).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// U40a (1), U40b: a built-in secret's text is replaced; what is not
    /// text stays; the other arguments are as written.
    #[test]
    fn a_built_in_secrets_text_is_replaced_and_nothing_else() {
        let marks = ArgumentMarks::built_in("aegis.secret.write");
        assert_eq!(
            marks.shown(&json!({"path": "deploy/key", "value": "the words", "sealed_value": 7})),
            json!({"path": "deploy/key", "value": NOT_SHOWN, "sealed_value": 7})
        );
        assert_eq!(
            marks.shown(&json!({"value": {"a": "one", "b": [true, "two", null]}})),
            json!({"value": {"a": NOT_SHOWN, "b": [true, NOT_SHOWN, null]}})
        );
    }

    /// U40a (2), U40b: each built-in address is kept by the rule of
    /// `RedactedUrl`, where it stands in an object and in each item of an
    /// array; an address that is not text is left as it is.
    #[test]
    fn built_in_addresses_are_kept_by_the_rule_of_redacted_url() {
        let written = "https://name:word@git.example.invalid/o/r.git";
        let shown = "https://git.example.invalid/o/r.git";
        for (tool, name) in [
            ("aegis.git.clone", "repo_url"),
            ("web.fetch", "url"),
            ("aegis.identity.issuer.put", "jwks_url"),
        ] {
            assert_eq!(
                ArgumentMarks::built_in(tool).shown(&json!({name: written, "other": written})),
                json!({name: shown, "other": written}),
                "{tool}"
            );
        }
        for tool in ["aegis.edge.daemon.release", "aegis.edge.spoke.bootstrap"] {
            assert_eq!(
                ArgumentMarks::built_in(tool)
                    .shown(&json!({"release": {"url": written, "sha256": "ab"}})),
                json!({"release": {"url": shown, "sha256": "ab"}}),
                "{tool}"
            );
        }
        for tool in [
            "aegis.task.execute",
            "aegis.agent.generate",
            "aegis.execute.intent",
            "aegis.workflow.generate",
            "aegis.workflow.run",
        ] {
            assert_eq!(
                ArgumentMarks::built_in(tool).shown(&json!({
                    "repositories": [{"url": written, "ref": "main"}, {"binding_id": "b"}, 3]
                })),
                json!({"repositories": [{"url": shown, "ref": "main"}, {"binding_id": "b"}, 3]}),
                "{tool}"
            );
        }
        assert_eq!(
            ArgumentMarks::built_in("web.fetch").shown(&json!({"url": 5})),
            json!({"url": 5})
        );
    }

    /// A tool the table does not name has no marks, and arguments that are
    /// not an object are kept as written.
    #[test]
    fn a_tool_without_marks_keeps_its_arguments_as_written() {
        let marks = ArgumentMarks::built_in("fs.write");
        assert!(marks.is_empty());
        let written = json!({"path": "a.txt", "content": "https://name:word@host.example/x"});
        assert_eq!(marks.shown(&written), written);
        assert_eq!(
            ArgumentMarks::built_in("cmd.run").shown(&json!("a line")),
            json!("a line")
        );
    }

    /// U40b: a listed schema marks a secret by `writeOnly: true` or `format:
    /// password`, in its properties, in a nested object and in an array's
    /// items; not where it gives a fixed list of values, and not at its top.
    #[test]
    fn a_listed_schema_marks_its_secrets() {
        let schema = json!({
            "type": "object",
            "writeOnly": true,
            "properties": {
                "pass": {"type": "string", "format": "password"},
                "pin": {"type": "string", "writeOnly": true},
                "mode": {"type": "string", "writeOnly": true, "enum": ["fast", "slow"]},
                "fixed": {"format": "password", "const": "x"},
                "plain": {"type": "string", "writeOnly": false},
                "login": {"type": "object", "properties": {
                    "user": {"type": "string"},
                    "word": {"type": "string", "format": "password"}
                }},
                "keys": {"type": "array", "items": {"type": "string", "writeOnly": true}}
            }
        });
        let marks = ArgumentMarks::of_schema(&schema);
        assert_eq!(
            marks.shown(&json!({
                "pass": "p", "pin": "1234", "mode": "fast", "fixed": "x", "plain": "seen",
                "login": {"user": "u", "word": "w"}, "keys": ["k1", "k2", 3]
            })),
            json!({
                "pass": NOT_SHOWN, "pin": NOT_SHOWN, "mode": "fast", "fixed": "x", "plain": "seen",
                "login": {"user": "u", "word": NOT_SHOWN}, "keys": [NOT_SHOWN, NOT_SHOWN, 3]
            })
        );
    }

    /// A schema that is no object, or has no marks, marks nothing; one
    /// nested past the bound is read to the bound and no further.
    #[test]
    fn a_schema_is_read_to_a_bound() {
        assert!(ArgumentMarks::of_schema(&json!(true)).is_empty());
        let unmarked = json!({"properties": {"a": {"type": "string"}}});
        assert!(ArgumentMarks::of_schema(&unmarked).is_empty());
        let mut schema = json!({"type": "string", "format": "password"});
        for _ in 0..(MAX_SCHEMA_DEPTH + 4) {
            schema = json!({"type": "object", "properties": {"in": schema}});
        }
        assert!(ArgumentMarks::of_schema(&schema).is_empty());
    }

    /// The table's marks and a schema's hold together.
    #[test]
    fn marks_of_the_table_and_of_a_schema_hold_together() {
        let listed = ArgumentMarks::of_schema(&json!({
            "properties": {"header": {"type": "string", "writeOnly": true}}
        }));
        let marks = ArgumentMarks::built_in("web.fetch").and(&listed);
        assert_eq!(
            marks.shown(&json!({"url": "https://u:p@host.example/a", "header": "h"})),
            json!({"url": "https://host.example/a", "header": NOT_SHOWN})
        );
    }

    /// U40d: names and sizes, and no value.
    #[test]
    fn argument_sizes_are_names_and_bytes_and_no_value() {
        let written = json!({"url": "https://host.example/a", "depth": 12, "deep": {"a": "b"}});
        let line = argument_sizes(&written);
        let read: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(read, json!({"url": 22, "depth": 2, "deep": 9}));
        assert!(!line.contains("host.example"), "{line}");
        assert_eq!(
            argument_sizes(&json!("four")),
            json!({"arguments": 4}).to_string()
        );
        let many: Map<String, Value> = (0..(MAX_LOGGED_NAMES + 3))
            .map(|n| (format!("a{n:03}"), json!(n)))
            .collect();
        let read: Value = serde_json::from_str(&argument_sizes(&Value::Object(many))).unwrap();
        assert_eq!(read["more_arguments"], 3);
        assert_eq!(read.as_object().map(Map::len), Some(MAX_LOGGED_NAMES + 1));
        let long = "n".repeat(MAX_LOGGED_NAME_CHARS + 10);
        let line = argument_sizes(&json!({long.clone(): "v"}));
        let read: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(read[&long[..MAX_LOGGED_NAME_CHARS]], 1);
    }
}
