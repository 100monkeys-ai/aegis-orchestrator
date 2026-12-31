// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The one list of what can be done with a host state or a provider state,
//! and where (ADR-157, Update `equal-users-and-exact-plans-2026-12-25`, E1;
//! zaru ITEM-2333). People and agents are equal users of these states, so
//! every ability exists as a tool an agent calls, at the command line and in
//! Zaru, or the list says why it does not.
//!
//! The list is `state_abilities.json`, beside this file. Tests hold the code
//! to it: the state tools of `tool_invocation_service` and the subcommands of
//! `aegis host-state` and `aegis provider-state` are each compared with it,
//! so an ability added in one place only fails a test until the list names
//! the other places or gives the reason. Zaru's tree holds a copy of the same
//! text and compares its routes with it.

use serde::Deserialize;

/// The list, as it stands in the tree.
pub const LIST: &str = include_str!("state_abilities.json");

/// One place an ability may exist in: named by `at`, or `why_not` says why
/// it is not there.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    /// The tool's name, the command's words after `aegis`, or Zaru's request
    /// as `METHOD /path`.
    pub at: Option<String>,
    /// Why the ability is not in this place.
    pub why_not: Option<String>,
    /// The argument or option that asks for it, where the place serves more
    /// than one ability.
    pub how: Option<String>,
}

/// One ability of a family of states, and each place it exists in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ability {
    /// `host_state` or `provider_state`.
    pub family: String,
    pub ability: String,
    pub tool: Place,
    pub command: Place,
    pub zaru: Place,
}

#[derive(Deserialize)]
struct List {
    abilities: Vec<Ability>,
}

/// Every ability on the list, in its order.
pub fn abilities() -> Result<Vec<Ability>, serde_json::Error> {
    serde_json::from_str::<List>(LIST).map(|list| list.abilities)
}
