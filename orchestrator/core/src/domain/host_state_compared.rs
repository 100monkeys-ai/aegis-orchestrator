// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A version of a host state beside the one a host last applied (AEGIS
//! ADR-157): what a plan can say before anybody approved it. Both sides are
//! manifests this node keeps, so no host is asked and nothing of one is told.
//! A secret stands as its name, `path#field`.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use super::host_state::HostStateSpec;

/// The most entries one resource is told with; one more says how many are left out.
const CHANGES_MAX: usize = 2000;
/// The most pairs of lines compared; past it the part that differs is told whole.
const PAIRS_MAX: usize = 4_000_000;

/// Each resource in which `now` differs from `earlier`, in the state's order,
/// then those `now` no longer has. Without `earlier` every resource is new.
pub fn compared(earlier: Option<&HostStateSpec>, now: &HostStateSpec) -> Vec<Value> {
    let earlier = earlier
        .map(HostStateSpec::told_resources)
        .unwrap_or_default();
    let now = now.told_resources();
    let with_id = |all: &[Map<String, Value>], id: Option<&Value>| {
        all.iter().find(|r| r.get("id") == id).cloned()
    };
    let mut told = Vec::new();
    for r in &now {
        match with_id(&earlier, r.get("id")) {
            None => told.push(resource(r, "added", differences(&Map::new(), r))),
            Some(before) if before == *r => {}
            Some(before) => told.push(resource(r, "changed", differences(&before, r))),
        }
    }
    for r in &earlier {
        if with_id(&now, r.get("id")).is_none() {
            told.push(resource(r, "removed", differences(r, &Map::new())));
        }
    }
    told
}

fn resource(r: &Map<String, Value>, change: &str, mut changes: Vec<Value>) -> Value {
    let left_out = changes.len().saturating_sub(CHANGES_MAX);
    if left_out > 0 {
        changes.truncate(CHANGES_MAX);
        changes.push(json!({ "what": "more", "change": "changed", "to": left_out.to_string() }));
    }
    json!({ "id": r.get("id"), "kind": r.get("kind"), "change": change, "changes": changes })
}

fn differences(before: &Map<String, Value>, now: &Map<String, Value>) -> Vec<Value> {
    let fields: BTreeSet<&String> = before.keys().chain(now.keys()).collect();
    let mut out = Vec::new();
    for field in fields {
        let (from, to) = (before.get(field), now.get(field));
        if from == to || matches!(field.as_str(), "id" | "kind") {
            continue;
        }
        let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
        let (from, to) = (from.map(text), to.map(text));
        if [&from, &to].into_iter().flatten().any(|t| t.contains('\n')) {
            lines(
                field,
                from.as_deref().unwrap_or(""),
                to.as_deref().unwrap_or(""),
                &mut out,
            );
            continue;
        }
        let change = match (&from, &to) {
            (None, _) => "added",
            (_, None) => "removed",
            _ => "changed",
        };
        let mut entry = json!({ "what": field, "change": change });
        for (side, value) in [("from", from), ("to", to)] {
            if let Some(value) = value {
                entry[side] = json!(value);
            }
        }
        out.push(entry);
    }
    out
}

/// The lines only `before` has, by their numbers there, then those only `now`
/// has, by theirs.
fn lines(field: &str, before: &str, now: &str, out: &mut Vec<Value>) {
    let b: Vec<&str> = before.lines().collect();
    let n: Vec<&str> = now.lines().collect();
    let head = b.iter().zip(&n).take_while(|(x, y)| x == y).count();
    let tail = b[head..]
        .iter()
        .rev()
        .zip(n[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (bm, nm) = (&b[head..b.len() - tail], &n[head..n.len() - tail]);
    let (b_kept, n_kept) = common(bm, nm);
    let found = out.len();
    for (i, text) in bm.iter().enumerate().filter(|(i, _)| !b_kept[*i]) {
        out.push(json!({
            "what": "line", "field": field, "name": (head + i + 1).to_string(),
            "change": "removed", "from": text,
        }));
    }
    for (i, text) in nm.iter().enumerate().filter(|(i, _)| !n_kept[*i]) {
        out.push(json!({
            "what": "line", "field": field, "name": (head + i + 1).to_string(),
            "change": "added", "to": text,
        }));
    }
    if out.len() == found {
        out.push(json!({ "what": "line_ends", "field": field, "change": "changed" }));
    }
}

/// Which lines of each side belong to the longest run both have in order.
fn common(b: &[&str], n: &[&str]) -> (Vec<bool>, Vec<bool>) {
    let (mut b_kept, mut n_kept) = (vec![false; b.len()], vec![false; n.len()]);
    if b.len().saturating_mul(n.len()) > PAIRS_MAX {
        return (b_kept, n_kept);
    }
    let width = n.len() + 1;
    let mut best = vec![0u32; (b.len() + 1) * width];
    for i in (0..b.len()).rev() {
        for j in (0..n.len()).rev() {
            best[i * width + j] = if b[i] == n[j] {
                best[(i + 1) * width + j + 1] + 1
            } else {
                best[(i + 1) * width + j].max(best[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < b.len() && j < n.len() {
        if b[i] == n[j] {
            b_kept[i] = true;
            n_kept[j] = true;
            i += 1;
            j += 1;
        } else if best[(i + 1) * width + j] >= best[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    (b_kept, n_kept)
}

#[cfg(test)]
#[path = "host_state_compared_tests.rs"]
mod tests;
