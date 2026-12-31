// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One apply at a time on a host (ADR-157 E3). The host keeps them apart. An
//! apply only gives it a name to hold, and says in plain words which apply
//! the host was still working on when it took no other.

use serde_json::{json, Value};
use uuid::Uuid;

use super::HostRun;
use crate::domain::host_state::HostState;

/// `state_arg` with the name of the apply that sends it. A host whose daemon
/// does not know the field ignores it.
pub(super) fn named(state_arg: &Value, apply: Uuid, state: &HostState) -> Value {
    let mut named = state_arg.clone();
    named["apply"] = json!({ "id": apply, "state": state.name, "version": state.version });
    named
}

/// `run`, failed, whose error names the apply its host was still working on. The name
/// comes from the host, so only what a name can be is repeated.
pub(super) fn told(mut run: HostRun) -> HostRun {
    let busy = run.report.as_ref().and_then(|r| r.get("busy"));
    let Some(busy) = busy.filter(|b| b.is_object()) else {
        return run;
    };
    let mut words = String::from("this host is still working on another apply");
    let state = busy["state"].as_str().filter(|s| {
        (1..=63).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    });
    if let Some(state) = state {
        words.push_str(&format!(", {state}"));
    }
    if let Some(version) = busy["version"].as_u64() {
        words.push_str(&format!(" version {version}"));
    }
    if let Some(id) = busy["id"].as_str().and_then(|s| s.parse::<Uuid>().ok()) {
        words.push_str(&format!(" ({id})"));
    }
    words.push_str("; nothing was changed");
    run.ok = false;
    run.error = Some(words);
    run
}
