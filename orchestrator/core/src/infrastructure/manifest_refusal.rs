// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the refusal of an agent's or a workflow's manifest, or of a provider
//! registration, says.
//!
//! A refusal names the place and what belongs there, never what stands
//! there: the refusal is kept in run records and logs. A place is a field
//! the kind takes or an entry's number, and for text that is not YAML a line
//! and a column. A sentence of our own types that repeats a text or a long
//! number of the manifest shows `…` for it.

use schemars::JsonSchema;
use serde::de::value::StringDeserializer;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, Expected, IntoDeserializer,
    MapAccess, SeqAccess, Unexpected, VariantAccess, Visitor,
};
use serde_yaml::Value;
use std::collections::BTreeSet;
use std::fmt;

/// The value the YAML `text` holds, or where it stops being YAML.
pub(crate) fn yaml_value<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_yaml::from_str(text).map_err(|error| {
        let why = if error.to_string().contains("duplicate entry") {
            "a map names one key twice"
        } else {
            "the text cannot be read as YAML"
        };
        match error.location() {
            Some(at) => format!("{why}, at line {}, column {}", at.line(), at.column()),
            None => why.to_string(),
        }
    })
}

/// The manifest `value` holds, or why it is none.
pub(crate) fn manifest<T: DeserializeOwned + JsonSchema>(value: Value) -> Result<T, String> {
    serde_yaml::from_value(value.clone()).map_err(|_| {
        let mut names = BTreeSet::new();
        if let Ok(schema) = serde_json::to_value(schemars::schema_for!(T)) {
            add_field_names(&schema, &mut names);
        }
        refusal::<T>(&value, &names)
    })
}

/// The `T` the JSON `value` holds, or why it is none.
pub(crate) fn from_json<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|_| match serde_yaml::to_value(&value) {
        Ok(value) => refusal::<T>(&value, &BTreeSet::new()),
        Err(_) => NOT_ITS_SHAPE.to_string(),
    })
}

const NOT_ITS_SHAPE: &str = "it does not have the shape of its kind";

/// Why `value` is not a `T`: it is read once more, by a reader whose errors
/// hold no value. `names` are the fields a place may name beside those the
/// type itself tells.
fn refusal<T: DeserializeOwned>(value: &Value, names: &BTreeSet<String>) -> String {
    T::deserialize(At { value, names }).err().map_or_else(
        || NOT_ITS_SHAPE.to_string(),
        |refusal| refusal.without(value).to_string(),
    )
}

/// The names of every field a JSON Schema describes.
fn add_field_names(schema: &serde_json::Value, names: &mut BTreeSet<String>) {
    match schema {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Object(fields)) = map.get("properties") {
                names.extend(fields.keys().cloned());
            }
            map.values().for_each(|part| add_field_names(part, names));
        }
        serde_json::Value::Array(parts) => {
            parts.iter().for_each(|part| add_field_names(part, names));
        }
        _ => {}
    }
}

#[derive(Debug)]
enum Place {
    Field(String),
    Entry(String),
}

/// Why a value is refused, and where it stands.
#[derive(Debug)]
struct Refusal {
    /// The innermost first.
    places: Vec<Place>,
    what: String,
    /// `what` was written by the type that refused, which may have repeated
    /// the value.
    in_its_words: bool,
    /// It is the map that is refused, not the key it was found at.
    of_the_map: bool,
}

impl Refusal {
    fn new(what: String) -> Self {
        Self {
            places: Vec::new(),
            what,
            in_its_words: false,
            of_the_map: false,
        }
    }

    fn of_the_map(what: String) -> Self {
        Self {
            of_the_map: true,
            ..Self::new(what)
        }
    }

    fn at(mut self, place: Place) -> Self {
        self.places.push(place);
        self
    }

    /// Without the texts `value` holds.
    fn without(mut self, value: &Value) -> Self {
        if std::mem::take(&mut self.in_its_words) {
            let mut held = Vec::new();
            add_texts(value, &mut held);
            // The longest first, so that no part of one is left.
            held.sort_by_key(|text| std::cmp::Reverse(text.len()));
            for text in held {
                self.what = self.what.replace(&text, "…");
            }
        }
        self
    }
}

/// The texts and long numbers in `value`, also as a quoted text writes them
/// and as small letters do: a type may have read a text so, as a host's name is
/// read, before it refused it. Only that form is added, and capital letters are
/// not ignored as a whole, so that a sentence keeps its own `TCP` where the
/// manifest says `tcp`.
fn add_texts(value: &Value, held: &mut Vec<String>) {
    let mut add = |text: &str| {
        if !text.is_empty() {
            held.push(text.to_string());
        }
    };
    match value {
        Value::Null | Value::Bool(_) => {}
        Value::Number(number) => {
            let number = number.to_string();
            if number.len() > 3 {
                add(&number);
            }
        }
        Value::String(text) => {
            add(text);
            add(text.trim());
            add(&text.escape_debug().to_string());
            add(&text.trim().to_lowercase());
            add(&text.trim().to_ascii_lowercase());
        }
        Value::Sequence(list) => list.iter().for_each(|value| add_texts(value, held)),
        Value::Mapping(map) => map.values().for_each(|value| add_texts(value, held)),
        Value::Tagged(tagged) => add_texts(&tagged.value, held),
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut before: Option<&Place> = None;
        for place in self.places.iter().rev() {
            match (before, place) {
                (None, Place::Field(name) | Place::Entry(name)) => f.write_str(name)?,
                (Some(Place::Field(_)), Place::Field(name)) => write!(f, ".{name}")?,
                (Some(_), Place::Field(name) | Place::Entry(name)) => write!(f, ", {name}")?,
            }
            before = Some(place);
        }
        if before.is_some() {
            f.write_str(": ")?;
        }
        f.write_str(&self.what)
    }
}

impl std::error::Error for Refusal {}

/// What belongs somewhere, in words of a manifest's author.
fn belongs(expected: &dyn Expected) -> String {
    let expected = expected.to_string();
    if expected.starts_with("struct ") {
        "a map of its fields".to_string()
    } else if expected.contains("enum ") {
        "one of its kinds".to_string()
    } else {
        expected
    }
}

fn kind_of(found: &Unexpected<'_>) -> &'static str {
    match found {
        Unexpected::Bool(_) => "true or false",
        Unexpected::Unsigned(_) | Unexpected::Signed(_) => "a whole number",
        Unexpected::Float(_) => "a number",
        Unexpected::Char(_) | Unexpected::Str(_) => "text",
        Unexpected::Unit | Unexpected::Option => "nothing",
        Unexpected::Seq => "a list",
        Unexpected::Map => "a map",
        _ => "something else",
    }
}

impl de::Error for Refusal {
    fn custom<T: fmt::Display>(what: T) -> Self {
        let what = what.to_string();
        if what.starts_with("data did not match any variant") {
            return Self::new("none of the shapes it may have fits".to_string());
        }
        Self {
            in_its_words: true,
            ..Self::new(what)
        }
    }

    fn invalid_type(found: Unexpected<'_>, expected: &dyn Expected) -> Self {
        Self::new(format!(
            "{} belongs here, not {}",
            belongs(expected),
            kind_of(&found)
        ))
    }

    fn invalid_value(found: Unexpected<'_>, expected: &dyn Expected) -> Self {
        Self::new(format!(
            "{} belongs here, and this is {} that is not",
            belongs(expected),
            kind_of(&found)
        ))
    }

    fn invalid_length(entries: usize, expected: &dyn Expected) -> Self {
        Self::new(format!(
            "{} belongs here, not {entries} entries",
            belongs(expected)
        ))
    }

    fn unknown_variant(_: &str, takes: &'static [&'static str]) -> Self {
        Self::new(format!("one of these belongs here: {}", takes.join(", ")))
    }

    fn unknown_field(_: &str, takes: &'static [&'static str]) -> Self {
        Self::of_the_map(format!(
            "it has a field it does not take; it takes {}",
            takes.join(", ")
        ))
    }

    fn missing_field(field: &'static str) -> Self {
        Self::of_the_map(format!("`{field}` is missing"))
    }

    fn duplicate_field(field: &'static str) -> Self {
        Self::of_the_map(format!("`{field}` is there twice"))
    }
}

/// A value, read as [`serde_yaml::from_value`] reads it.
#[derive(Clone, Copy)]
struct At<'a> {
    value: &'a Value,
    names: &'a BTreeSet<String>,
}

impl<'a> At<'a> {
    fn list(self, list: &'a [Value]) -> List<'a> {
        List {
            left: list.iter(),
            number: 0,
            names: self.names,
        }
    }

    fn map(
        self,
        entries: Vec<(&'a Value, &'a Value)>,
        fields: &'static [&'static str],
    ) -> Map<'a> {
        Map {
            left: entries.into_iter(),
            number: 0,
            value: None,
            fields,
            names: self.names,
        }
    }

    fn visit<V: Visitor<'a>>(
        self,
        visitor: V,
        fields: &'static [&'static str],
    ) -> Result<V::Value, Refusal> {
        match self.value {
            Value::Null => visitor.visit_unit(),
            Value::Bool(value) => visitor.visit_bool(*value),
            Value::Number(number) => {
                if let Some(number) = number.as_u64() {
                    visitor.visit_u64(number)
                } else if let Some(number) = number.as_i64() {
                    visitor.visit_i64(number)
                } else {
                    visitor.visit_f64(number.as_f64().unwrap_or(f64::NAN))
                }
            }
            Value::String(text) => visitor.visit_borrowed_str(text),
            Value::Sequence(list) => visitor.visit_seq(self.list(list)),
            Value::Mapping(map) => {
                let mut entries: Vec<(&Value, &Value)> = map.iter().collect();
                entries.sort_by(|a, b| a.0.as_str().cmp(&b.0.as_str()));
                visitor.visit_map(self.map(entries, fields))
            }
            Value::Tagged(tagged) => {
                return Self {
                    value: &tagged.value,
                    ..self
                }
                .visit(visitor, fields)
            }
        }
        .map_err(|refusal: Refusal| refusal.without(self.value))
    }
}

impl<'de> Deserializer<'de> for At<'de> {
    type Error = Refusal;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Refusal> {
        self.visit(visitor, &[])
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Refusal> {
        match self.value {
            Value::Null => visitor.visit_seq(self.list(&[])),
            _ => self.visit(visitor, &[]),
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Refusal> {
        self.deserialize_struct("", &[], visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Refusal> {
        match self.value {
            Value::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
        .map_err(|refusal: Refusal| refusal.without(self.value))
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Refusal> {
        visitor
            .visit_newtype_struct(self)
            .map_err(|refusal: Refusal| refusal.without(self.value))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Refusal> {
        match self.value {
            Value::Null => visitor.visit_map(self.map(Vec::new(), fields)),
            // A type would read a list as its fields in order.
            Value::Sequence(_) => Err(de::Error::invalid_type(Unexpected::Seq, &visitor)),
            _ => self.visit(visitor, fields),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Refusal> {
        let (name, content) = match self.value {
            Value::String(name) => (name.clone(), None),
            Value::Tagged(tagged) => {
                let tag = tagged.tag.to_string();
                let name = tag.strip_prefix('!').unwrap_or(&tag).to_string();
                (name, Some(&tagged.value))
            }
            _ => return Err(de::Error::unknown_variant("", variants)),
        };
        visitor
            .visit_enum(Choice {
                name,
                content: content.map(|value| Self { value, ..self }),
            })
            .map_err(|refusal: Refusal| refusal.without(self.value))
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Refusal> {
        visitor.visit_unit()
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct tuple tuple_struct identifier
    }
}

struct List<'a> {
    left: std::slice::Iter<'a, Value>,
    number: usize,
    names: &'a BTreeSet<String>,
}

impl<'de> SeqAccess<'de> for List<'de> {
    type Error = Refusal;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Refusal> {
        let Some(value) = self.left.next() else {
            return Ok(None);
        };
        self.number += 1;
        let names = self.names;
        seed.deserialize(At { value, names })
            .map(Some)
            .map_err(|refusal| refusal.at(Place::Entry(format!("entry {}", self.number))))
    }
}

/// A map's entries, by name: a map's order in the file means nothing.
struct Map<'a> {
    left: std::vec::IntoIter<(&'a Value, &'a Value)>,
    number: usize,
    /// The value of the key read last, and its place.
    value: Option<(Place, &'a Value)>,
    fields: &'static [&'static str],
    names: &'a BTreeSet<String>,
}

impl<'de> MapAccess<'de> for Map<'de> {
    type Error = Refusal;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Refusal> {
        let Some((key, value)) = self.left.next() else {
            return Ok(None);
        };
        self.number += 1;
        let entry = format!("entry {} in alphabetical order", self.number);
        let place = match key.as_str() {
            Some(name) if self.fields.contains(&name) || self.names.contains(name) => {
                Place::Field(name.to_string())
            }
            _ => Place::Entry(entry.clone()),
        };
        self.value = Some((place, value));
        let names = self.names;
        seed.deserialize(At { value: key, names })
            .map(Some)
            .map_err(|refusal| {
                if refusal.of_the_map {
                    refusal
                } else {
                    refusal.at(Place::Entry(format!("the name of {entry}")))
                }
            })
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, Refusal> {
        let Some((place, value)) = self.value.take() else {
            return Err(Refusal::new(NOT_ITS_SHAPE.to_string()));
        };
        let names = self.names;
        seed.deserialize(At { value, names })
            .map_err(|refusal| refusal.at(place))
    }
}

/// One choice of several: its name, and what stands under its tag.
struct Choice<'a> {
    name: String,
    content: Option<At<'a>>,
}

impl<'de> EnumAccess<'de> for Choice<'de> {
    type Error = Refusal;
    type Variant = Content<'de>;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Content<'de>), Refusal> {
        let name: StringDeserializer<Refusal> = self.name.into_deserializer();
        Ok((seed.deserialize(name)?, Content(self.content)))
    }
}

struct Content<'a>(Option<At<'a>>);

impl<'a> Content<'a> {
    fn some(self) -> Result<At<'a>, Refusal> {
        self.0
            .ok_or_else(|| Refusal::new("this choice needs a value of its own".to_string()))
    }
}

impl<'de> VariantAccess<'de> for Content<'de> {
    type Error = Refusal;

    fn unit_variant(self) -> Result<(), Refusal> {
        match self.0 {
            None => Ok(()),
            Some(at) if at.value.is_null() => Ok(()),
            Some(_) => Err(Refusal::new("this choice takes no value".to_string())),
        }
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, Refusal> {
        seed.deserialize(self.some()?)
    }

    fn tuple_variant<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, Refusal> {
        self.some()?.visit(visitor, &[])
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Refusal> {
        self.some()?.visit(visitor, fields)
    }
}

#[cfg(test)]
#[path = "manifest_refusal_tests.rs"]
mod tests;
