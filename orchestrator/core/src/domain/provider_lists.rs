// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a provider kind of a stored API says of lists (AEGIS ADR-157, Update
//! of 2026-12-30, R5 to R8): how an object is found by its name where the
//! provider names it by an id of its own, how a list is read in pages, and
//! which fields are sets. All of it is data. Here is also how a read object
//! is compared with a declared one.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::domain::provider_api::ApiOperation;
use crate::domain::provider_registration::{placed_field, project, ToolConverge, ToolShape};

/// The most pages of one list that are read.
pub const MAX_PAGES: u64 = 50;

/// How many entries a page is asked for, where the kind names a parameter.
const PAGE_SIZE: u64 = 100;

/// How an object is found that the provider names by an id of its own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Find {
    /// The operation that lists the objects.
    pub list: String,
    /// Fixed arguments of `list`, sent with each of its pages.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, Value>,
    /// The field of its answer that holds the list; empty: the answer is it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub items: String,
    /// The entry's field that equals the identity field of that name.
    pub by: String,
    /// The entry's id.
    pub id: String,
    /// The path parameter of `read`, `update` and `delete` the id fills.
    #[serde(rename = "as")]
    pub parameter: String,
}

/// The parameters that ask for one page of a list. A kind whose lists are each
/// answered whole says `whole_lists` in their place.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Pages {
    pub page: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// The field of each page's answer, beside the list, that holds how many
    /// entries the whole list has. A list with another number was not read
    /// whole, or holds what the connection may not see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<String>,
}

impl Pages {
    /// What asks for page `number`, counted from 1.
    pub fn ask(&self, args: &mut Map<String, Value>, number: u64) {
        args.insert(self.page.clone(), json!(number));
        if let Some(size) = &self.size {
            args.insert(size.clone(), json!(PAGE_SIZE));
        }
    }
}

/// The operation that turns a declared name into the provider's id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Resolve {
    pub operation: String,
    /// Its arguments: `{"$field": name}` is the resource's identity field of
    /// that name, `{"$entry": true}` the declared name, anything else itself.
    pub args: Map<String, Value>,
}

fn is_entry(value: &Value) -> bool {
    *value == json!({ "$entry": true })
}

impl Resolve {
    pub fn args_for(&self, identity: &Value, entry: &str) -> Value {
        let filled = self.args.iter().map(|(name, value)| {
            let value = match placed_field(value) {
                Some(field) => identity.get(field).cloned().unwrap_or(Value::Null),
                None if is_entry(value) => json!(entry),
                None => value.clone(),
            };
            (name.clone(), value)
        });
        Value::Object(filled.collect())
    }
}

/// A field whose entries have no order. With calls of its own it is no field
/// of the object: a list that is read and replaced whole beside it, declared
/// by names and written by ids.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SetRule {
    pub field: String,
    /// The field of an entry that names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<String>,
    /// Where the list stands in the answer of `read`, as [`Find::items`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub items: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve: Option<Resolve>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<String>,
    /// The argument of `write` that takes the ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
    /// Whether `create` takes the ids too, under the same argument.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_create: bool,
}

/// The calls of a set that has its own.
#[derive(Debug, Clone, Copy)]
pub struct SetCalls<'a> {
    pub read: &'a str,
    pub items: &'a str,
    pub by: &'a str,
    pub id: &'a str,
    pub resolve: &'a Resolve,
    pub write: &'a str,
    pub argument: &'a str,
}

impl SetRule {
    pub fn calls(&self) -> Option<SetCalls<'_>> {
        Some(SetCalls {
            read: self.read.as_deref()?,
            items: &self.items,
            by: self.by.as_deref()?,
            id: self.id.as_deref()?,
            resolve: self.resolve.as_ref()?,
            write: self.write.as_deref()?,
            argument: self.argument.as_deref()?,
        })
    }

    fn names_a_call(&self) -> bool {
        self.read.is_some()
            || !self.items.is_empty()
            || self.id.is_some()
            || self.resolve.is_some()
            || self.write.is_some()
            || self.argument.is_some()
            || self.in_create
    }
}

/// An operation a kind names for its lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListOperation<'a> {
    pub role: &'static str,
    pub id: &'a str,
    pub writes: bool,
    /// Its arguments, where they are the kind's own; else its path is filled
    /// from what names the object.
    pub args: Option<&'a Map<String, Value>>,
}

pub fn list_operations<'a>(find: Option<&'a Find>, sets: &'a [SetRule]) -> Vec<ListOperation<'a>> {
    let of = |role, id, writes| ListOperation {
        role,
        id,
        writes,
        args: None,
    };
    let mut all = Vec::new();
    all.extend(find.map(|find| of("find.list", find.list.as_str(), false)));
    for set in sets {
        all.extend(set.read.as_deref().map(|id| of("sets.read", id, false)));
        all.extend(set.write.as_deref().map(|id| of("sets.write", id, true)));
        all.extend(set.resolve.as_ref().map(|resolve| ListOperation {
            args: Some(&resolve.args),
            ..of("sets.resolve", resolve.operation.as_str(), false)
        }));
    }
    all
}

/// Every problem of a kind's `find`, `pages` and `sets`.
pub fn list_problems(
    by_api: bool,
    identity: &[String],
    shape: Option<&ToolShape>,
    find: Option<&Find>,
    pages: Option<&Pages>,
    whole_lists: bool,
    sets: &[SetRule],
) -> Vec<String> {
    let mut p = Vec::new();
    let mut need = |holds: bool, problem: String| {
        if !holds {
            p.push(problem);
        }
    };
    let any = find.is_some() || pages.is_some() || whole_lists || !sets.is_empty();
    let has_list = find.is_some() || sets.iter().any(|set| set.read.is_some());
    need(
        by_api || !any,
        "find, pages and sets are for a kind with an api".into(),
    );
    // Of a list that has more pages than were read, an entry reads as absent.
    need(
        !by_api || !has_list || pages.is_some() != whole_lists,
        "a kind with a list says either pages, or whole_lists where each of its lists is answered whole".into(),
    );
    need(
        has_list || !whole_lists,
        "whole_lists needs a list: find, or a set with read".into(),
    );
    let named = |name: &str| identity.iter().any(|field| field == name);
    if let Some(find) = find {
        need(
            named(&find.by),
            format!("find.by {:?} is no identity field", find.by),
        );
        need(
            !find.id.is_empty() && !find.parameter.is_empty(),
            "find.id and find.as must name the entry's id and a path parameter".into(),
        );
        let given = named(&find.parameter)
            || shape.is_some_and(|shape| shape.args.contains_key(&find.parameter));
        need(
            !given,
            format!("find.as {:?} is given already", find.parameter),
        );
        for (name, value) in &find.args {
            let asks_for_a_page =
                pages.is_some_and(|pages| &pages.page == name || pages.size.as_ref() == Some(name));
            need(
                !name.is_empty() && !named(name) && *name != find.parameter && !asks_for_a_page,
                format!("find.args {name:?} is given already, or is no name"),
            );
            need(
                value.is_string() || value.is_number() || value.is_boolean(),
                format!("find.args {name:?} must be text, a number, true or false"),
            );
        }
        need(
            shape.is_none_or(|shape| shape.absent.is_none()),
            "shape.absent is not for a kind with find: only the whole list says that an object is absent".into(),
        );
    }
    if let Some(pages) = pages {
        need(
            !pages.page.is_empty() && pages.size.as_deref() != Some(""),
            "pages.page and pages.size must name parameters".into(),
        );
        need(
            has_list,
            "pages needs a list: find, or a set with read".into(),
        );
        if let Some(total) = &pages.total {
            need(
                !total.is_empty(),
                "pages.total must name the field that holds the count of a list".into(),
            );
            let beside = find.is_none_or(|find| !find.items.is_empty())
                && sets
                    .iter()
                    .all(|set| set.read.is_none() || !set.items.is_empty());
            need(
                beside,
                "pages.total stands beside the list, so find and each set with read must name items".into(),
            );
        }
    }
    let placed = shape.and_then(|shape| shape.placed());
    let mut seen = std::collections::HashSet::new();
    for set in sets {
        let field = set.field.as_str();
        need(
            !["", "id", "kind", "state"].contains(&field) && !named(field) && seen.insert(field),
            format!("sets field {field:?} must be one field of the resource, named once"),
        );
        let in_object = placed.as_ref().map(|placed| placed.contains(&field));
        if !set.names_a_call() {
            need(
                in_object != Some(false),
                format!("sets field {field:?} is not placed by shape.object"),
            );
            continue;
        }
        need(
            in_object != Some(true),
            format!("sets field {field:?} has calls of its own and is placed by shape.object too"),
        );
        let Some(calls) = set.calls() else {
            need(
                false,
                format!(
                    "sets field {field:?} needs read, by, id, resolve, write and argument together"
                ),
            );
            continue;
        };
        need(
            ![calls.by, calls.id, calls.argument].contains(&""),
            format!("sets field {field:?}: by, id and argument must not be empty"),
        );
        need(
            calls.resolve.args.values().any(is_entry),
            format!("sets field {field:?}: resolve must be given the entry"),
        );
        for other in calls.resolve.args.values().filter_map(placed_field) {
            need(
                named(other),
                format!(
                    "sets field {field:?}: resolve takes {other:?}, which is no identity field"
                ),
            );
        }
    }
    p
}

/// A set with calls of its own, as a resource declares it.
#[derive(Debug, Clone, PartialEq)]
pub struct DeclaredSet {
    pub rule: SetRule,
    pub names: Vec<String>,
}

/// Take the sets with calls of their own out of `declared`, and check the
/// form of the others.
pub fn take_sets(
    rules: &[SetRule],
    declared: &mut Map<String, Value>,
) -> Result<Vec<DeclaredSet>, String> {
    let mut taken = Vec::new();
    for rule in rules {
        let field = &rule.field;
        if rule.calls().is_none() {
            if declared.get(field).is_some_and(|value| !value.is_array()) {
                return Err(format!("{field} must be a list"));
            }
            continue;
        }
        let Some(value) = declared.remove(field) else {
            continue;
        };
        let names: Option<Vec<String>> = value.as_array().and_then(|entries| {
            let name = |entry: &Value| entry.as_str().filter(|s| !s.is_empty()).map(str::to_string);
            entries.iter().map(name).collect()
        });
        let names = names.ok_or_else(|| format!("{field} must be a list of names"))?;
        for (i, name) in names.iter().enumerate() {
            if let Some(first) = names[..i].iter().position(|earlier| earlier == name) {
                return Err(format!(
                    "{field} names the same twice: entries {} and {}",
                    first + 1,
                    i + 1
                ));
            }
        }
        taken.push(DeclaredSet {
            rule: rule.clone(),
            names,
        });
    }
    Ok(taken)
}

/// A field of the compared object whose entries have no order.
#[derive(Debug, Clone, PartialEq)]
pub struct Unordered {
    pub path: Vec<String>,
    pub by: Option<String>,
}

/// Where the fields of `rules` without calls of their own stand in the object.
pub fn unordered(rules: &[SetRule], shape: Option<&ToolShape>) -> Vec<Unordered> {
    fn walk(template: &Value, field: &str, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        if placed_field(template) == Some(field) {
            out.push(path.clone());
        } else if let Value::Object(fields) = template {
            for (name, inner) in fields {
                path.push(name.clone());
                walk(inner, field, path, out);
                path.pop();
            }
        }
    }
    let object = shape.and_then(|shape| shape.object.as_ref());
    let mut all = Vec::new();
    for rule in rules.iter().filter(|rule| rule.calls().is_none()) {
        let mut paths = Vec::new();
        match object {
            Some(object) => walk(object, &rule.field, &mut Vec::new(), &mut paths),
            None => paths.push(vec![rule.field.clone()]),
        }
        all.extend(paths.into_iter().map(|path| Unordered {
            path,
            by: rule.by.clone(),
        }));
    }
    all
}

/// What a resource's kind says of lists.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lists {
    pub find: Option<Find>,
    pub pages: Option<Pages>,
    pub unordered: Vec<Unordered>,
    pub sets: Vec<DeclaredSet>,
}

/// `value` as a report shows it: text without its quotes.
pub fn shown(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

/// How much a report shows of one name and of one value, in characters.
const MAX_NAME: usize = 100;
const MAX_VALUE: usize = 200;
/// How much two long values that differ show of what they share before it.
const SHARED: usize = 20;

/// Whether a reader does not see `c` as itself: it breaks the line, is not
/// drawn, or turns the text around it.
pub(super) fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// `c` as a report shows it: by its number where it is not seen, and marked
/// where it would end the quotes it stands in.
fn drawn(c: char, quoted: bool) -> String {
    match c {
        '"' | '\\' if quoted => format!("\\{c}"),
        c if unseen(c) => c.escape_unicode().to_string(),
        c => c.to_string(),
    }
}

/// `text` within `most` characters, a longer one cut and said to be, with the
/// number of each character in place of one that is not seen.
fn legible(text: impl Iterator<Item = char>, most: usize) -> String {
    let mut room = most;
    let mut out = String::new();
    for c in text {
        let piece = drawn(c, false);
        let length = piece.chars().count();
        if length > room {
            out.push_str("... (cut)");
            break;
        }
        room -= length;
        out.push_str(&piece);
    }
    out
}

/// The first of `pieces` that fit into `most` characters, and whether they are
/// all of them.
fn fitting(pieces: impl Iterator<Item = String>, most: usize) -> (Vec<String>, bool) {
    let mut room = most;
    let mut fit = Vec::new();
    for piece in pieces {
        let length = piece.chars().count();
        if length > room {
            return (fit, false);
        }
        room -= length;
        fit.push(piece);
    }
    (fit, true)
}

/// `name` within [`MAX_NAME`] characters. A longer one shows how it begins and
/// how it ends: a workflow's branch stands at the end of its name.
fn legible_name(name: &str, quoted: bool) -> String {
    let pieces = || name.chars().map(move |c| drawn(c, quoted));
    let (whole, all) = fitting(pieces(), MAX_NAME);
    if all {
        return whole.concat();
    }
    let (begins, _) = fitting(pieces(), MAX_NAME / 2);
    let (mut ends, _) = fitting(pieces().rev(), MAX_NAME / 2);
    ends.reverse();
    format!("{}... (cut) ...{}", begins.concat(), ends.concat())
}

/// A name the provider gives, as a report shows it: one that is more than a
/// plain word stands in quotes, so that it reads as no words of the report.
fn name_shown(name: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | ':' | '@');
    if !name.is_empty() && name.chars().all(|c| plain(c) && !unseen(c)) {
        return legible_name(name, false);
    }
    format!("\"{}\"", legible_name(name, true))
}

/// Where a field stands, as a report shows it.
pub fn path_shown(path: &[String]) -> String {
    path.iter()
        .map(|name| name_shown(name))
        .collect::<Vec<_>>()
        .join(".")
}

/// An entry's name in a report: its field `by`, else the whole of it.
pub fn entry_name(entry: &Value, by: Option<&str>) -> String {
    match by.and_then(|by| entry.get(by)).unwrap_or(entry) {
        Value::String(name) => name_shown(name),
        other => legible(other.to_string().chars(), MAX_NAME),
    }
}

/// `value` as JSON, a long one cut and said to be.
pub fn told(value: &Value) -> String {
    legible(value.to_string().chars(), MAX_VALUE)
}

/// Both values; of a long one what begins shortly before they differ.
fn from_to(have: &Value, want: &Value) -> String {
    let (have, want) = (have.to_string(), want.to_string());
    let long = |text: &str| text.chars().count() > MAX_VALUE;
    let start = if long(&have) || long(&want) {
        let same = have.chars().zip(want.chars()).take_while(|(h, w)| h == w);
        same.count().saturating_sub(SHARED)
    } else {
        0
    };
    let from = |text: &str| {
        let rest = legible(text.chars().skip(start), MAX_VALUE);
        if start == 0 {
            rest
        } else {
            format!("...{rest}")
        }
    };
    format!("from {} to {}", from(&have), from(&want))
}

/// Whether `path` is one of `places` or inside of one.
fn at_or_in(path: &[String], places: &[Vec<String>]) -> bool {
    places.iter().any(|place| path.starts_with(place))
}

fn digest(of: Vec<Value>) -> String {
    crate::domain::run_tree::sha256_hex(Value::Array(of).to_string().as_bytes())
}

/// The digest of the fields a write leaves out and of their whole values, but
/// for those at or in `but`; none where none is left.
pub fn left_out_digest(left_out: &[(Vec<String>, Value)], but: &[Vec<String>]) -> Option<String> {
    let all: Vec<Value> = left_out
        .iter()
        .filter(|(path, _)| !at_or_in(path, but))
        .map(|field| json!(field))
        .collect();
    (!all.is_empty()).then(|| digest(all))
}

/// The entries by which two sets differ, by name; a changed one with its old
/// and its new value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetChange {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    /// The removed and the changed entries as they were read, whole.
    pub was: Vec<Value>,
}

impl SetChange {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// What takes `have` to `want`. Only declared fields of an entry count.
    pub fn between(have: &[Value], want: &[Value], by: Option<&str>) -> Self {
        let mut left: Vec<&Value> = have.iter().collect();
        let mut unmatched = Vec::new();
        for entry in want {
            match left.iter().position(|h| project(Some(*h), entry) == *entry) {
                Some(i) => {
                    left.remove(i);
                }
                None => unmatched.push(entry),
            }
        }
        let mut change = Self::default();
        for entry in unmatched {
            let named = by.and_then(|by| entry.get(by).map(|name| (by, name)));
            let twin =
                named.and_then(|(by, name)| left.iter().position(|h| h.get(by) == Some(name)));
            match twin {
                Some(i) => {
                    let held = left.remove(i);
                    let name = entry_name(entry, by);
                    change
                        .changed
                        .push(format!("{name} {}", from_to(held, entry)));
                    change.was.push(held.clone());
                }
                None => change.added.push(entry_name(entry, by)),
            }
        }
        change.removed = left.iter().map(|h| entry_name(h, by)).collect();
        change.was.extend(left.into_iter().cloned());
        change
    }

    /// What takes the entries `have` to `want`, each a name and its id.
    pub fn of_ids(have: &[(String, Value)], want: &[(String, Value)]) -> Self {
        let only_in = |these: &[(String, Value)], those: &[(String, Value)]| {
            these
                .iter()
                .filter(|(_, id)| !those.iter().any(|(_, other)| other == id))
                .map(|(name, id)| format!("{name} (id {})", shown(id)))
                .collect()
        };
        Self {
            added: only_in(want, have),
            removed: only_in(have, want),
            changed: Vec::new(),
            was: Vec::new(),
        }
    }

    pub fn said(&self) -> String {
        [
            ("add", &self.added),
            ("remove", &self.removed),
            ("change", &self.changed),
        ]
        .into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(verb, names)| format!("{verb} {}", names.join(", ")))
        .collect::<Vec<_>>()
        .join(" and ")
    }
}

/// A declared field with another value than the one that was read.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub path: Vec<String>,
    pub have: Value,
    pub want: Value,
}

/// How a read object differs from the declared one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Compared {
    pub differs: Vec<Difference>,
    pub sets: Vec<(Vec<String>, SetChange)>,
    /// The declared fields the answer does not carry, with their values.
    pub unseen: Vec<(Vec<String>, Value)>,
}

impl Compared {
    pub fn is_empty(&self) -> bool {
        self.differs.is_empty() && self.sets.is_empty() && self.unseen.is_empty()
    }

    /// Every field that is not known to be as declared.
    pub fn fields(&self) -> Vec<String> {
        let mut fields = self.other_than_declared();
        fields.extend(self.not_shown());
        fields
    }

    /// The fields that were read with another value than the declared one.
    pub fn other_than_declared(&self) -> Vec<String> {
        let sets = self.sets.iter().map(|(path, _)| path);
        self.differs
            .iter()
            .map(|field| &field.path)
            .chain(sets)
            .map(|path| path.join("."))
            .collect()
    }

    /// The digest of what was read with another value than the declared one,
    /// whole, but for what is at or in `but`.
    pub fn digest(&self, but: &[Vec<String>]) -> String {
        let fields = self
            .differs
            .iter()
            .filter(|field| !at_or_in(&field.path, but))
            .map(|field| json!([field.path, field.have]));
        let sets = self
            .sets
            .iter()
            .filter(|(path, _)| !at_or_in(path, but))
            .map(|(path, change)| {
                // The provider may answer them in another order each time.
                let mut was: Vec<String> = change.was.iter().map(Value::to_string).collect();
                was.sort();
                json!([path, change.added, was])
            });
        digest(fields.chain(sets).collect())
    }

    /// The declared fields the answer does not carry.
    pub fn not_shown(&self) -> Vec<String> {
        self.unseen.iter().map(|(path, _)| path.join(".")).collect()
    }

    /// What a plan says would be written.
    pub fn would(&self) -> Vec<String> {
        let mut said = Vec::new();
        if !self.differs.is_empty() {
            let fields: Vec<String> = self
                .differs
                .iter()
                .map(|field| {
                    let path = field.path.join(".");
                    format!("{path} {}", from_to(&field.have, &field.want))
                })
                .collect();
            said.push(format!("would set {}", fields.join(", ")));
        }
        for (path, change) in &self.sets {
            let field = path.join(".");
            said.push(format!("would change {field}: {}", change.said()));
        }
        for (path, value) in &self.unseen {
            said.push(format!(
                "not checked: {}, which the provider does not show; an apply would write {}",
                path.join("."),
                told(value)
            ));
        }
        said
    }

    fn walk(
        &mut self,
        have: Option<&Value>,
        want: &Value,
        path: &mut Vec<String>,
        unordered: &[Unordered],
    ) {
        let Some(have) = have else {
            self.unseen.push((path.clone(), want.clone()));
            return;
        };
        let rule = unordered.iter().find(|rule| rule.path == *path);
        match (rule, have, want) {
            (Some(rule), Value::Array(h), Value::Array(w)) => {
                let change = SetChange::between(h, w, rule.by.as_deref());
                if !change.is_empty() {
                    self.sets.push((path.clone(), change));
                }
            }
            (_, Value::Object(h), Value::Object(w)) => {
                for (name, value) in w {
                    path.push(name.clone());
                    self.walk(h.get(name), value, path, unordered);
                    path.pop();
                }
            }
            _ if project(Some(have), want) == *want => {}
            _ => self.differs.push(Difference {
                path: path.clone(),
                have: have.clone(),
                want: want.clone(),
            }),
        }
    }
}

/// What `have` holds inside of `want` and `want` does not name, by its path: a
/// field, or an entry of a list that is as no declared one is. The entries
/// that go from a set are named where the set is compared.
fn left_out_of(
    have: &Value,
    want: &Value,
    path: &mut Vec<String>,
    unordered: &[Unordered],
    out: &mut Vec<(Vec<String>, Value)>,
) {
    match (have, want) {
        (Value::Object(have), Value::Object(want)) => {
            for (name, value) in have {
                path.push(name.clone());
                match want.get(name) {
                    Some(want) => left_out_of(value, want, path, unordered, out),
                    None if value.is_null() => {}
                    None => out.push((path.clone(), value.clone())),
                }
                path.pop();
            }
        }
        (Value::Array(have), Value::Array(want)) => {
            let rule = unordered.iter().find(|rule| rule.path == *path);
            let by = rule.and_then(|rule| rule.by.as_deref());
            let mut inside = |at: usize, entry: &Value, name: String, path: &mut Vec<String>| {
                path.push(name);
                left_out_of(&have[at], entry, path, unordered, out);
                path.pop();
            };
            // The places of the held entries that no declared one is yet.
            let mut left: Vec<usize> = (0..have.len()).collect();
            let mut changed = Vec::new();
            for (i, entry) in want.iter().enumerate() {
                let named = by.and_then(|by| Some((by, entry.get(by)?)));
                let same = left.iter().position(|at| match named {
                    Some((by, name)) => have[*at].get(by) == Some(name),
                    None => project(Some(&have[*at]), entry) == *entry,
                });
                match same {
                    Some(found) => {
                        let at = left.remove(found);
                        let name = named.map_or_else(|| at.to_string(), |(_, name)| shown(name));
                        inside(at, entry, name, path);
                    }
                    None if named.is_none() => changed.push((i, entry)),
                    None => {}
                }
            }
            // One that was changed most likely stands where it stood.
            for (i, entry) in changed {
                if left.contains(&i) {
                    inside(i, entry, i.to_string(), path);
                }
            }
            if rule.is_none() {
                for at in left {
                    let mut path = path.clone();
                    path.push(at.to_string());
                    out.push((path, have[at].clone()));
                }
            }
        }
        _ => {}
    }
}

/// The value at `path` in `object`.
pub fn value_at<'a>(object: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter()
        .try_fold(object, |value, name| value.get(name.as_str()))
}

/// The entries of a list an operation answered.
pub fn entries(body: Option<Value>, items: &str) -> Result<Vec<Value>, String> {
    let list = match items {
        "" => body,
        items => body.and_then(|mut body| body.get_mut(items).map(Value::take)),
    };
    match list {
        Some(Value::Array(list)) => Ok(list),
        _ => Err("the provider answered 200 without the list".to_string()),
    }
}

/// The most that is kept of one list, all of its pages together, in bytes.
const MAX_LIST: usize = 1024 * 1024;

/// A list as its pages are read: of each entry only the `fields` it is told
/// apart by, its name and its id, because one page may be megabytes.
pub struct KeptList<'a> {
    fields: [&'a str; 2],
    entries: Vec<Value>,
    bytes: usize,
}

impl<'a> KeptList<'a> {
    pub fn of(fields: [&'a str; 2]) -> Self {
        Self {
            fields,
            entries: Vec::new(),
            bytes: 0,
        }
    }

    /// Add a page, or say that the list is longer than one is read.
    pub fn add(&mut self, page: Vec<Value>) -> Result<(), String> {
        for entry in page {
            let kept: Map<String, Value> = self
                .fields
                .iter()
                .filter_map(|field| Some((field.to_string(), entry.get(*field)?.clone())))
                .collect();
            let kept = Value::Object(kept);
            self.bytes += kept.to_string().len();
            if self.bytes > MAX_LIST {
                return Err("the provider has a longer list than is read".to_string());
            }
            self.entries.push(kept);
        }
        Ok(())
    }

    /// Refuse a list whose length is not the `count` the provider gave with
    /// it. An entry that came twice, because it moved to the next page while
    /// the list was read, is one by its id.
    pub fn has(&self, count: Option<u64>) -> Result<(), String> {
        let id = self.fields[1];
        let ids: std::collections::HashSet<String> = self
            .entries
            .iter()
            .map(|entry| entry.get(id).unwrap_or(&Value::Null).to_string())
            .collect();
        match count {
            Some(count) if count == ids.len() as u64 => Ok(()),
            Some(count) => Err(format!(
                "the provider counts {count} entries and lists {}, so the list is not whole",
                ids.len()
            )),
            None => Err("the provider does not say how many entries its list has".to_string()),
        }
    }

    pub fn all(self) -> Vec<Value> {
        self.entries
    }
}

/// An id an answer gives: a whole number, or 1 to 64 letters, digits, `-` and
/// `_`. It is put into paths, so nothing else is taken for one.
pub fn found_id(id: Option<&Value>) -> Result<Value, String> {
    let fits = |text: &str| {
        (1..=64).contains(&text.len())
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    match id {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(json!(n)),
        Some(Value::String(text)) if fits(text) => Ok(json!(text)),
        _ => Err("the provider's list gives an entry an id that is none".into()),
    }
}

impl Find {
    /// The id of the one entry of the whole list `all` that has `name`; none
    /// where no entry has it.
    pub fn in_list(&self, all: &[Value], name: &Value) -> Result<Option<Value>, String> {
        let mut ids: Vec<Value> = Vec::new();
        for entry in all.iter().filter(|e| e.get(&self.by) == Some(name)) {
            let id = found_id(entry.get(&self.id))?;
            // One that moved to the next page while the list was read.
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        match ids.len() {
            0 | 1 => Ok(ids.pop()),
            _ => Err(format!(
                "more than one object is named {}: ids {}",
                shown(name),
                ids.iter().map(shown).collect::<Vec<_>>().join(", ")
            )),
        }
    }
}

impl ToolConverge {
    /// How `have` differs from what is declared. What only says where the
    /// object stands is not compared.
    pub fn compare(&self, have: &Value) -> Compared {
        let mut compared = Compared::default();
        for (field, value) in self.declared.as_object().into_iter().flatten() {
            if !self.is_its_address(field, value) {
                let mut path = vec![field.clone()];
                compared.walk(have.get(field), value, &mut path, &self.lists.unordered);
            }
        }
        compared
    }

    /// What `have` holds and a write of the declared object does not carry, by
    /// its path: inside of each declared field, and at the object's top where
    /// the write replaces the `whole` of it. What names the object and a set
    /// with calls of its own are not lost by it.
    pub fn left_out(&self, have: &Value, whole: bool) -> Vec<(Vec<String>, Value)> {
        let mut out = Vec::new();
        let (Some(have), Some(want)) = (have.as_object(), self.declared.as_object()) else {
            return out;
        };
        let elsewhere = |name: &String| {
            self.addressed.contains(name)
                || self.identity.get(name).is_some()
                || self
                    .lists
                    .find
                    .as_ref()
                    .is_some_and(|find| &find.id == name)
                || self.lists.sets.iter().any(|set| &set.rule.field == name)
        };
        for (name, value) in have {
            match want.get(name) {
                Some(want) => {
                    let mut path = vec![name.clone()];
                    left_out_of(value, want, &mut path, &self.lists.unordered, &mut out);
                }
                None if whole && !value.is_null() && !elsewhere(name) => {
                    out.push((vec![name.clone()], value.clone()));
                }
                None => {}
            }
        }
        out
    }

    /// The object has the id `id`, which its operations' paths take.
    pub fn found_as(&mut self, id: &Value) {
        if let (Some(find), Some(identity)) = (&self.lists.find, self.identity.as_object_mut()) {
            identity.insert(find.parameter.clone(), id.clone());
        }
    }

    /// The arguments of `operation` that reads or deletes the object: what
    /// names it, without the name an id was found by.
    pub fn address(&self, operation: &ApiOperation) -> Value {
        let mut args = self.identity.as_object().cloned().unwrap_or_default();
        if let Some(find) = &self.lists.find {
            if !operation.path_parameters.contains(&find.by) {
                args.remove(&find.by);
            }
        }
        Value::Object(args)
    }

    /// Only what the path of `operation` takes of what names the object.
    pub fn path_values(&self, operation: &ApiOperation) -> Map<String, Value> {
        operation
            .path_parameters
            .iter()
            .filter_map(|name| Some((name.clone(), self.identity.get(name)?.clone())))
            .collect()
    }
}

#[cfg(test)]
#[path = "provider_lists_tests.rs"]
mod tests;
