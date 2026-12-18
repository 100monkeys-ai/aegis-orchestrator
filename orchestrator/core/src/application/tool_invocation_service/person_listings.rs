// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's listing of their remote servers' tools, kept in this
//! process's memory for a minute.
//!
//! `GET /v1/seal/tools` lists, for a person's session or API key, the tools
//! of each remote server they hold a binding of, through the SEAL gateway.
//! That enumeration dials every chosen server and can take seconds, and
//! Zaru Web lists before each call. So the answer for one person, one
//! security context and one choice of bindings is kept for [`FRESH_FOR`]:
//! a list inside that window is answered from it and dials nothing.
//!
//! What is kept, and where: the tools listed (names, descriptions and
//! input schemas), and when they were listed. No credential, no header,
//! nothing written to a store; a process restart forgets it all. A listing
//! in which any chosen server went unlisted is not kept, so a failure is
//! asked again on the next list. Connecting or dropping a binding changes
//! the choice of bindings, and so the key: the next list dials.

use crate::infrastructure::tool_router::ToolMetadata;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a person's listing answers without a dial.
pub(super) const FRESH_FOR: Duration = Duration::from_secs(60);

/// One person's listing: the tenant, the person, the security context it
/// was filtered by and the bindings chosen for each server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PersonListingKey {
    pub tenant: String,
    pub user: String,
    pub security_context: String,
    /// The chosen bindings, as the JSON of the choices map (its keys
    /// sorted, so one choice is one key).
    pub choices: String,
}

#[derive(Debug, Default)]
pub(super) struct PersonListingMemory {
    entries: Mutex<HashMap<PersonListingKey, (Vec<ToolMetadata>, Instant)>>,
}

impl PersonListingMemory {
    /// The listing kept for `key`, when it is younger than the window.
    pub(super) fn fresh(&self, key: &PersonListingKey, now: Instant) -> Option<Vec<ToolMetadata>> {
        let entries = self.entries.lock().ok()?;
        let (tools, at) = entries.get(key)?;
        (now.saturating_duration_since(*at) < FRESH_FOR).then(|| tools.clone())
    }

    /// Keep `tools` as `key`'s listing at `now`, and forget every listing
    /// past the window.
    pub(super) fn listed(&self, key: PersonListingKey, tools: Vec<ToolMetadata>, now: Instant) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.retain(|_, (_, at)| now.saturating_duration_since(*at) < FRESH_FOR);
            entries.insert(key, (tools, now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(user: &str) -> PersonListingKey {
        PersonListingKey {
            tenant: "t".into(),
            user: user.into(),
            security_context: "c".into(),
            choices: "{}".into(),
        }
    }

    fn tool(name: &str) -> ToolMetadata {
        ToolMetadata {
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_listing_answers_inside_the_window_and_not_after() {
        let memory = PersonListingMemory::default();
        let at = Instant::now();
        memory.listed(key("a"), vec![tool("s.x")], at);
        assert_eq!(
            memory
                .fresh(&key("a"), at + Duration::from_secs(59))
                .map(|t| t.len()),
            Some(1)
        );
        assert!(memory.fresh(&key("a"), at + FRESH_FOR).is_none());
        assert!(
            memory.fresh(&key("b"), at).is_none(),
            "another person's key"
        );
    }

    #[test]
    fn a_listing_past_the_window_is_forgotten_at_the_next_keep() {
        let memory = PersonListingMemory::default();
        let at = Instant::now();
        memory.listed(key("a"), vec![tool("s.x")], at);
        memory.listed(key("b"), vec![tool("s.y")], at + FRESH_FOR);
        assert_eq!(memory.entries.lock().unwrap().len(), 1);
    }
}
