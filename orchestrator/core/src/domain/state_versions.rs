// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stored versions of a host state or a provider state, read and
//! compared (zaru ITEM-2333). Every registration is kept as a version of its
//! name; only the newest is active, and archiving a state leaves none active.
//! `aegis.host_state.get` and `aegis.provider_state.get` read any of them by
//! its number and say what changed between two, so a person and an agent see
//! the same history. An earlier text comes back only by registering it again
//! as a new version, with a plan and a yes like any other.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::domain::host_state::{manifest_sha256, HostState, HostStateStatus};
use crate::domain::provider_state::ProviderState;

/// The most pairs of lines [`line_diff`] compares one by one. The comparison
/// keeps a number for each pair, so two long texts that differ throughout
/// would take the memory of their lengths multiplied; past this, the part
/// that differs is told as removed and then added, whole.
const MAX_COMPARED_PAIRS: usize = 1_000_000;

/// One stored version of a state as its store holds it: the text as it was
/// registered, not parsed, so a version written under older rules is still
/// listed and compared.
#[derive(Debug, Clone, PartialEq)]
pub struct StateVersion {
    pub version: i32,
    pub status: HostStateStatus,
    pub manifest_yaml: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

impl From<&HostState> for StateVersion {
    fn from(state: &HostState) -> Self {
        Self {
            version: state.version,
            status: state.status,
            manifest_yaml: state.manifest_yaml.clone(),
            created_by: state.created_by.clone(),
            created_at: state.created_at,
        }
    }
}

impl From<&ProviderState> for StateVersion {
    fn from(state: &ProviderState) -> Self {
        Self {
            version: state.version,
            status: state.status,
            manifest_yaml: state.manifest_yaml.clone(),
            created_by: state.created_by.clone(),
            created_at: state.created_at,
        }
    }
}

/// What a `get` answers beside the state it shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Chosen {
    /// The number of the version to show.
    pub version: i32,
    /// Every stored version, the newest first, without its text.
    pub versions: Value,
    /// What changed from the version named `against`, when one was named.
    pub compared: Option<Value>,
}

fn mark(sign: &str, line: &str) -> String {
    format!("{sign}{line}")
}

/// `from` and `to` line by line: a line both hold after two spaces, one only
/// `from` holds after `- `, one only `to` holds after `+ `, in the order of
/// the texts. Where a line changed, the old one stands before the new one.
pub fn line_diff(from: &str, to: &str) -> String {
    let old: Vec<&str> = from.lines().collect();
    let new: Vec<&str> = to.lines().collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let a = &old[head..old.len() - tail];
    let b = &new[head..new.len() - tail];
    let mut out: Vec<String> = Vec::with_capacity(old.len() + new.len());
    out.extend(old[..head].iter().map(|line| mark("  ", line)));
    if a.len().saturating_mul(b.len()) > MAX_COMPARED_PAIRS {
        out.extend(a.iter().map(|line| mark("- ", line)));
        out.extend(b.iter().map(|line| mark("+ ", line)));
    } else {
        // longest[i * width + j]: how many lines `a` from `i` and `b` from
        // `j` have in common, in order.
        let width = b.len() + 1;
        let mut longest = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                longest[i * width + j] = if a[i] == b[j] {
                    longest[(i + 1) * width + j + 1] + 1
                } else {
                    longest[(i + 1) * width + j].max(longest[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            if a[i] == b[j] {
                out.push(mark("  ", a[i]));
                i += 1;
                j += 1;
            } else if longest[(i + 1) * width + j] >= longest[i * width + j + 1] {
                out.push(mark("- ", a[i]));
                i += 1;
            } else {
                out.push(mark("+ ", b[j]));
                j += 1;
            }
        }
        out.extend(a[i..].iter().map(|line| mark("- ", line)));
        out.extend(b[j..].iter().map(|line| mark("+ ", line)));
    }
    out.extend(old[old.len() - tail..].iter().map(|line| mark("  ", line)));
    out.join("\n")
}

/// The version a call names under `key`: a whole number of one or more, as a
/// number or as its digits; none when the call names none.
pub fn version_number(given: Option<&Value>, key: &str) -> Result<Option<i32>, String> {
    let number = match given {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(_) => None,
    };
    number
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n >= 1)
        .map(Some)
        .ok_or_else(|| {
            format!("`{key}` is the number of a stored version: a whole number, 1 or more")
        })
}

/// The numbers of `versions`, as a sentence lists them.
fn numbers(versions: &[StateVersion]) -> String {
    let all: Vec<String> = versions.iter().map(|v| v.version.to_string()).collect();
    all.join(", ")
}

/// The version `number` of `name`, or the refusal that names those it has.
fn find_version<'a>(
    name: &str,
    versions: &'a [StateVersion],
    number: i32,
) -> Result<&'a StateVersion, String> {
    versions
        .iter()
        .find(|v| v.version == number)
        .ok_or_else(|| {
            format!(
                "{name} has no version {number}; it has {}",
                numbers(versions)
            )
        })
}

/// A version as a list of them tells it: without its text, by its digest.
fn listed(v: &StateVersion) -> Value {
    json!({
        "version": v.version,
        "status": v.status.as_str(),
        "created_by": v.created_by,
        "created_at": v.created_at.to_rfc3339(),
        "manifest_sha256": manifest_sha256(&v.manifest_yaml),
    })
}

/// What is told of the state `name` with the stored `versions`, the newest
/// first: `versions`, each without its text; `version`, the one named, whole;
/// and `compared`, what changed from the version named `against` to the one
/// named, or to the active one when none is named. A version that was never
/// stored is refused by naming those that were.
pub fn read(
    name: &str,
    versions: &[StateVersion],
    version: Option<i32>,
    against: Option<i32>,
) -> Result<Value, String> {
    let mut answer = json!({
        "name": name,
        "versions": versions.iter().map(listed).collect::<Vec<_>>(),
    });
    let shown = match version {
        Some(number) => Some(find_version(name, versions, number)?),
        None => None,
    };
    if let Some(shown) = shown {
        answer["version"] = json!({
            "name": name,
            "version": shown.version,
            "status": shown.status.as_str(),
            "manifest_yaml": shown.manifest_yaml,
            "created_by": shown.created_by,
            "created_at": shown.created_at.to_rfc3339(),
        });
    }
    if let Some(against) = against {
        let from = find_version(name, versions, against)?;
        let to = match shown {
            Some(shown) => shown,
            None => versions
                .iter()
                .find(|v| v.status == HostStateStatus::Active)
                .ok_or_else(|| {
                    format!(
                        "{name} has no active version to compare with: name the other one as `version`"
                    )
                })?,
        };
        answer["compared"] = json!({
            "from": from.version,
            "to": to.version,
            "changed": from.manifest_yaml != to.manifest_yaml,
            "diff": line_diff(&from.manifest_yaml, &to.manifest_yaml),
        });
    }
    Ok(answer)
}

/// Why a state none of whose versions is active is not read without naming
/// one: it was archived, and its versions are kept.
pub fn none_active(name: &str, versions: &[StateVersion]) -> String {
    format!(
        "{name} is archived; its versions {} are kept: name one as `version` to read it",
        numbers(versions)
    )
}

/// What a `get` of `name` shows: the version it names, else the active one,
/// with the list of all of them and the comparison it asks for.
pub fn choose(
    name: &str,
    versions: &[StateVersion],
    version: Option<i32>,
    against: Option<i32>,
) -> Result<Chosen, String> {
    let shown = match version {
        Some(number) => number,
        None => versions
            .iter()
            .find(|v| v.status == HostStateStatus::Active)
            .map(|v| v.version)
            .ok_or_else(|| none_active(name, versions))?,
    };
    let mut answer = read(name, versions, Some(shown), against)?;
    Ok(Chosen {
        version: shown,
        versions: answer["versions"].take(),
        compared: answer.get_mut("compared").map(Value::take),
    })
}

#[cfg(test)]
mod tests;
