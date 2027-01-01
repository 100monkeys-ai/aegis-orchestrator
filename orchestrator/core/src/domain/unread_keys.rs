// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Keys of a file that nothing reads
//!
//! A struct without `deny_unknown_fields` drops a key it has no field for and
//! says nothing. [`unread_keys`] reads a file as its type reads it and records
//! the path of each key dropped on the way. It asks the type itself, so a
//! known key is never recorded, whatever its value.
//!
//! Inside an enum that carries fields nothing is recorded: serde reads such a
//! value into a buffer of its own first. Those of the node configuration
//! refuse unknown keys.

use serde::de::value::StringDeserializer;
use serde::de::{
    DeserializeSeed, Deserializer, EnumAccess, Error, IntoDeserializer, MapAccess, SeqAccess,
    Visitor,
};
use serde::Deserialize;

/// The path of each key of `file` that a `T` read from it drops, in the order
/// of the file, and whether `file` reads as a `T`. After a failure the paths
/// are those found before it. A path holds no value of the file.
pub fn unread_keys<'de, T, D>(file: D) -> (Vec<String>, Result<(), D::Error>)
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    let mut unread = Vec::new();
    let read = T::deserialize(Watched {
        inner: file,
        path: String::new(),
        unread: &mut unread,
    });
    (unread, read.map(drop))
}

/// `key` as a path shows it. What is no setting's name may be a value on a
/// mistyped line, a password too, and is not shown.
fn shown(key: &str) -> &str {
    let is_name = !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if is_name {
        key
    } else {
        "(a key that is no setting's name)"
    }
}

/// A deserializer, visitor or seed at `path` of the file, which hands on what
/// it is asked and records the values that are asked for only to be dropped.
struct Watched<'a, X> {
    inner: X,
    path: String,
    unread: &'a mut Vec<String>,
}

impl<'a, X> Watched<'a, X> {
    /// `inner` at the same place of the file.
    fn around<Y>(self, inner: Y) -> (X, Watched<'a, Y>) {
        let watched = Watched {
            inner,
            path: self.path,
            unread: self.unread,
        };
        (self.inner, watched)
    }
}

macro_rules! hand_on_deserialize {
    ($($method:ident($($arg:ident: $ty:ty),*);)*) => {$(
        fn $method<V: Visitor<'de>>(
            self,
            $($arg: $ty,)*
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            let (inner, visitor) = self.around(visitor);
            inner.$method($($arg,)* visitor)
        }
    )*};
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Watched<'_, D> {
    type Error = D::Error;

    hand_on_deserialize! {
        deserialize_any();
        deserialize_bool();
        deserialize_i8();
        deserialize_i16();
        deserialize_i32();
        deserialize_i64();
        deserialize_i128();
        deserialize_u8();
        deserialize_u16();
        deserialize_u32();
        deserialize_u64();
        deserialize_u128();
        deserialize_f32();
        deserialize_f64();
        deserialize_char();
        deserialize_str();
        deserialize_string();
        deserialize_bytes();
        deserialize_byte_buf();
        deserialize_option();
        deserialize_unit();
        deserialize_unit_struct(name: &'static str);
        deserialize_newtype_struct(name: &'static str);
        deserialize_seq();
        deserialize_tuple(len: usize);
        deserialize_tuple_struct(name: &'static str, len: usize);
        deserialize_map();
        deserialize_struct(name: &'static str, fields: &'static [&'static str]);
        deserialize_enum(name: &'static str, variants: &'static [&'static str]);
        deserialize_identifier();
    }

    /// What a struct asks for the value of a key it has no field for.
    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.unread.push(self.path);
        self.inner.deserialize_ignored_any(visitor)
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

macro_rules! hand_on_visit {
    ($($method:ident: $ty:ty;)*) => {$(
        fn $method<E: Error>(self, value: $ty) -> Result<Self::Value, E> {
            self.inner.$method(value)
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Watched<'_, V> {
    type Value = V::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.expecting(f)
    }

    hand_on_visit! {
        visit_bool: bool;
        visit_i8: i8;
        visit_i16: i16;
        visit_i32: i32;
        visit_i64: i64;
        visit_i128: i128;
        visit_u8: u8;
        visit_u16: u16;
        visit_u32: u32;
        visit_u64: u64;
        visit_u128: u128;
        visit_f32: f32;
        visit_f64: f64;
        visit_char: char;
        visit_str: &str;
        visit_borrowed_str: &'de str;
        visit_string: String;
        visit_bytes: &[u8];
        visit_borrowed_bytes: &'de [u8];
        visit_byte_buf: Vec<u8>;
    }

    fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }

    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, value: D) -> Result<Self::Value, D::Error> {
        let (visitor, value) = self.around(value);
        visitor.visit_some(value)
    }

    fn visit_newtype_struct<D>(self, value: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let (visitor, value) = self.around(value);
        visitor.visit_newtype_struct(value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, entries: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_seq(Entries {
            inner: entries,
            path: self.path,
            at: 0,
            unread: self.unread,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, settings: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_map(Settings {
            inner: settings,
            path: self.path,
            value_path: String::new(),
            unread: self.unread,
        })
    }

    fn visit_enum<A: EnumAccess<'de>>(self, variant: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_enum(variant)
    }
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Watched<'_, S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, value: D) -> Result<Self::Value, D::Error> {
        let (seed, value) = self.around(value);
        seed.deserialize(value)
    }
}

/// The entries of a list at `path`.
struct Entries<'a, A> {
    inner: A,
    path: String,
    at: usize,
    unread: &'a mut Vec<String>,
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Entries<'_, A> {
    type Error = A::Error;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, A::Error> {
        let path = format!("{}[{}]", self.path, self.at);
        self.at += 1;
        self.inner.next_element_seed(Watched {
            inner: seed,
            path,
            unread: &mut *self.unread,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

/// The keys and values of a block at `path`.
struct Settings<'a, A> {
    inner: A,
    path: String,
    /// Where the value of the key read last stands.
    value_path: String,
    unread: &'a mut Vec<String>,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Settings<'_, A> {
    type Error = A::Error;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, A::Error> {
        let Some(key) = self.inner.next_key::<String>()? else {
            return Ok(None);
        };
        self.value_path = if self.path.is_empty() {
            shown(&key).to_string()
        } else {
            format!("{}.{}", self.path, shown(&key))
        };
        let key: StringDeserializer<A::Error> = key.into_deserializer();
        seed.deserialize(key).map(Some)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, A::Error> {
        self.inner.next_value_seed(Watched {
            inner: seed,
            path: std::mem::take(&mut self.value_path),
            unread: &mut *self.unread,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct File {
        name: String,
        #[serde(default)]
        block: Option<Block>,
        #[serde(default)]
        list: Vec<Block>,
        #[serde(default)]
        by_name: BTreeMap<String, Block>,
        #[serde(default)]
        labels: BTreeMap<String, String>,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Block {
        #[serde(default)]
        size: u32,
        #[serde(default, rename = "type")]
        kind: Option<String>,
    }

    fn unread(yaml: &str) -> Vec<String> {
        let (keys, read) = unread_keys::<File, _>(serde_yaml::Deserializer::from_str(yaml));
        read.unwrap_or_else(|e| panic!("{yaml}: {e}"));
        keys
    }

    #[test]
    fn a_key_is_named_with_its_path_wherever_it_stands() {
        assert_eq!(
            unread(
                "name: a\nnmae: b\nblock: { size: 1, sise: 2 }\nlist: [{ size: 1 }, { kind: x }]\nby_name: { one: { deep: { deeper: 1 } } }\n"
            ),
            ["nmae", "block.sise", "list[1].kind", "by_name.one.deep"]
        );
    }

    #[test]
    fn known_keys_are_not_named_whatever_their_value() {
        // `1.0` is text where text is asked for, as in the file itself.
        assert_eq!(
            unread("name: 1.0\nblock: null\nlist: []\nlabels: { any: thing, 7: seven }\n"),
            Vec::<String>::new()
        );
        assert_eq!(
            unread("name: a\nblock: { type: null, size: 0 }\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_key_that_is_no_name_is_not_shown() {
        assert_eq!(
            unread("name: a\nblock: { password=hunter2 }\n"),
            ["block.(a key that is no setting's name)"]
        );
    }

    #[test]
    fn a_file_that_does_not_read_is_an_error() {
        let (_, read) =
            unread_keys::<File, _>(serde_yaml::Deserializer::from_str("name: a\nlist: 3\n"));
        assert!(read.is_err());
    }
}
