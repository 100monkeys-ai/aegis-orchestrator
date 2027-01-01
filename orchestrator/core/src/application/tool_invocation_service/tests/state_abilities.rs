// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The state tools are held to the one list of abilities
//! (`domain/state_abilities.json`, zaru ITEM-2333): a tool of
//! `aegis.host_state.*` or `aegis.provider_state.*` that the list does not
//! name fails here, and so does a tool the list names that does not exist.

use std::collections::BTreeSet;

use crate::domain::state_abilities::{abilities, Ability};

const FAMILIES: [&str; 2] = ["host_state", "provider_state"];

fn listed() -> Vec<Ability> {
    abilities().expect("state_abilities.json is read as the list")
}

/// The tools the list names for `family`.
fn tools_of(family: &str) -> BTreeSet<String> {
    listed()
        .iter()
        .filter(|a| a.family == family)
        .filter_map(|a| a.tool.at.clone())
        .collect()
}

fn names(tools: &[&str]) -> BTreeSet<String> {
    tools.iter().map(|tool| tool.to_string()).collect()
}

#[test]
fn every_ability_names_each_place_or_says_why_it_is_not_there() {
    let all = listed();
    assert!(!all.is_empty(), "the list names no ability");
    let mut seen = BTreeSet::new();
    for a in &all {
        let (family, ability) = (a.family.as_str(), a.ability.as_str());
        assert!(
            FAMILIES.contains(&family),
            "{family} is no family of states"
        );
        assert!(
            seen.insert((family, ability)),
            "{family} {ability} is listed twice"
        );
        for (place, at) in [
            ("tool", &a.tool),
            ("command", &a.command),
            ("zaru", &a.zaru),
        ] {
            let said =
                |text: &Option<String>| text.as_deref().is_some_and(|t| !t.trim().is_empty());
            assert!(
                said(&at.at) != said(&at.why_not),
                "{family} {ability}: `{place}` names where it is with `at`, or says `why_not`, and not both"
            );
        }
    }
}

#[test]
fn every_state_tool_is_on_the_list_and_the_list_names_no_other() {
    assert_eq!(
        tools_of("host_state"),
        names(&super::super::host_states::HOST_STATE_TOOLS),
        "the list's host state tools (left) are not the tools that exist (right): \
         name the new tool in domain/state_abilities.json with its command and its \
         request in Zaru, or the reason it has none"
    );
    assert_eq!(
        tools_of("provider_state"),
        names(&super::super::provider_states::PROVIDER_STATE_TOOLS),
        "the list's provider state tools (left) are not the tools that exist (right): \
         name the new tool in domain/state_abilities.json with its command and its \
         request in Zaru, or the reason it has none"
    );
}

/// Not the same on purpose: the yes to an apply is a person's.
#[test]
fn no_tool_answers_an_approval() {
    for family in FAMILIES {
        let all = listed();
        let approve = all
            .iter()
            .find(|a| a.family == family && a.ability == "approve")
            .unwrap_or_else(|| panic!("{family} lists no `approve`"));
        assert_eq!(approve.tool.at, None, "{family}: an agent never approves");
        assert!(
            approve.zaru.at.is_some(),
            "{family}: a person approves in Zaru"
        );
    }
}
