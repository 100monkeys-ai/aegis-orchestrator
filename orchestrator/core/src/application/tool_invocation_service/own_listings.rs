// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The last good listing of each own-server binding, kept in this process's
//! memory (own-servers-antifragile (b); AEGIS ADR-137 R5, R6, R7, R8).
//!
//! What is kept, and where: the tools a binding's server listed (their
//! names, descriptions and input schemas, which the server publishes to
//! anyone holding the token), the time of that listing, and until when the
//! server asked not to be asked again. Nothing else: no credential, no
//! header, no URL beyond the key, nothing written to a store, nothing in the
//! gateway (R5's "nothing about it is kept after the call returns" stands
//! there), and the binding's stored metadata still holds only its reach
//! (R7). A process restart forgets it all, and a binding whose name or
//! address changes reads as a new key.
//!
//! Its use:
//! - a listing of the same binding within [`FRESH_FOR`] of a good one is
//!   answered from it and does not dial the server: a turn lists its
//!   chosen own servers when its MCP session connects and again for each
//!   `zaru.connection.needed`, and an agent's run on every model call;
//! - a server that asked to wait (a 429's `Retry-After`, relayed by the
//!   gateway) is not dialled before then; one that gave no wait, for
//!   [`RATE_LIMIT_HOLD`];
//! - when a listing fails, the last good listing younger than [`KEEP_FOR`]
//!   is answered in its place, marked with its age and the failure, so a
//!   server's blip neither hides its tools nor goes untold.

use crate::infrastructure::seal_gateway_proto::ToolSummary;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Mutex;

/// How long a good listing answers for its binding without a dial.
pub(super) const FRESH_FOR: chrono::Duration = chrono::Duration::seconds(60);
/// How long a good listing may stand in for one that failed.
pub(super) const KEEP_FOR: chrono::Duration = chrono::Duration::hours(24);
/// How long a server that limited requests and gave no wait is left alone.
pub(super) const RATE_LIMIT_HOLD: chrono::Duration = chrono::Duration::seconds(30);

/// A binding's listing as one server answered it: the binding, the
/// server's name and its address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ListingKey {
    pub binding_id: String,
    pub server: String,
    pub server_url: String,
}

#[derive(Debug, Clone)]
struct Remembered {
    good: Option<(Vec<ToolSummary>, DateTime<Utc>)>,
    /// Until when the server asked not to be dialled, and the refusal that
    /// asked.
    hold: Option<(DateTime<Utc>, super::gateway::ListingRefusal)>,
}

/// What a listing of one binding does now.
#[derive(Debug, Clone)]
pub(super) enum ListingPlan {
    /// A good listing younger than [`FRESH_FOR`]: answered as it is.
    Fresh(Vec<ToolSummary>),
    /// The server asked not to be dialled before `until`: its refusal,
    /// with the wait left, and the last good listing if one is kept.
    Held {
        refusal: super::gateway::ListingRefusal,
        last_good: Option<(Vec<ToolSummary>, DateTime<Utc>)>,
    },
    /// Dial the server.
    Dial,
}

#[derive(Debug)]
pub(super) struct OwnListingMemory {
    entries: Mutex<HashMap<ListingKey, Remembered>>,
    fresh_for: Mutex<chrono::Duration>,
}

impl Default for OwnListingMemory {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            fresh_for: Mutex::new(FRESH_FOR),
        }
    }
}

impl OwnListingMemory {
    /// What a listing of `key` does at `now`.
    pub fn plan(&self, key: &ListingKey, now: DateTime<Utc>) -> ListingPlan {
        let fresh_for = self.fresh_for.lock().map(|d| *d).unwrap_or(FRESH_FOR);
        let Ok(entries) = self.entries.lock() else {
            return ListingPlan::Dial;
        };
        let Some(remembered) = entries.get(key) else {
            return ListingPlan::Dial;
        };
        if let Some((until, refusal)) = &remembered.hold {
            if *until > now {
                let mut refusal = refusal.clone();
                refusal.retry_after_seconds = Some((*until - now).num_seconds().max(1) as u64);
                return ListingPlan::Held {
                    refusal,
                    last_good: kept(&remembered.good, now),
                };
            }
        }
        match &remembered.good {
            Some((tools, at)) if now - *at < fresh_for => ListingPlan::Fresh(tools.clone()),
            _ => ListingPlan::Dial,
        }
    }

    /// `key`'s server listed `tools` at `now`: the listing kept, any hold
    /// lifted.
    pub fn listed(&self, key: ListingKey, tools: Vec<ToolSummary>, now: DateTime<Utc>) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(
                key,
                Remembered {
                    good: Some((tools, now)),
                    hold: None,
                },
            );
        }
    }

    /// `key`'s listing was refused at `now`: held for the wait the server
    /// asked, or [`RATE_LIMIT_HOLD`] for a rate limit that gave none; the
    /// last good listing younger than [`KEEP_FOR`], if one is kept.
    pub fn refused(
        &self,
        key: ListingKey,
        refusal: &super::gateway::ListingRefusal,
        now: DateTime<Utc>,
    ) -> Option<(Vec<ToolSummary>, DateTime<Utc>)> {
        let Ok(mut entries) = self.entries.lock() else {
            return None;
        };
        let remembered = entries.entry(key).or_insert(Remembered {
            good: None,
            hold: None,
        });
        let wait = match refusal.retry_after_seconds {
            Some(seconds) => Some(crate::domain::time_span::delta(seconds)),
            None if refusal.code == "RATE_LIMIT_EXCEEDED" => Some(RATE_LIMIT_HOLD),
            None => None,
        };
        remembered.hold = wait
            .filter(|wait| *wait > chrono::Duration::zero())
            .map(|wait| (now + wait, refusal.clone()));
        kept(&remembered.good, now)
    }

    /// The last good listing of `key` younger than [`KEEP_FOR`], for a
    /// listing that failed without the gateway's refusal.
    pub fn last_good(
        &self,
        key: &ListingKey,
        now: DateTime<Utc>,
    ) -> Option<(Vec<ToolSummary>, DateTime<Utc>)> {
        let entries = self.entries.lock().ok()?;
        kept(&entries.get(key)?.good, now)
    }

    /// How long a good listing answers without a dial (tests set zero to
    /// reach the server each time).
    #[cfg(test)]
    pub fn set_fresh_for(&self, fresh_for: chrono::Duration) {
        if let Ok(mut current) = self.fresh_for.lock() {
            *current = fresh_for;
        }
    }
}

fn kept(
    good: &Option<(Vec<ToolSummary>, DateTime<Utc>)>,
    now: DateTime<Utc>,
) -> Option<(Vec<ToolSummary>, DateTime<Utc>)> {
    good.as_ref()
        .filter(|(_, at)| now - *at < KEEP_FOR)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ListingKey {
        ListingKey {
            binding_id: "b".to_string(),
            server: "acme".to_string(),
            server_url: "https://acme.example.test/mcp".to_string(),
        }
    }

    fn tool(name: &str) -> ToolSummary {
        ToolSummary {
            name: name.to_string(),
            ..Default::default()
        }
    }

    fn limited(wait: Option<u64>) -> super::super::gateway::ListingRefusal {
        super::super::gateway::ListingRefusal {
            code: "RATE_LIMIT_EXCEEDED".to_string(),
            message: "The 'acme' server is limiting requests.".to_string(),
            retry_after_seconds: wait,
        }
    }

    #[test]
    fn a_good_listing_is_fresh_for_a_minute_then_dialled() {
        let memory = OwnListingMemory::default();
        let t0 = Utc::now();
        assert!(matches!(memory.plan(&key(), t0), ListingPlan::Dial));
        memory.listed(key(), vec![tool("acme.read")], t0);
        assert!(matches!(
            memory.plan(&key(), t0 + chrono::Duration::seconds(59)),
            ListingPlan::Fresh(tools) if tools.len() == 1
        ));
        assert!(matches!(
            memory.plan(&key(), t0 + chrono::Duration::seconds(61)),
            ListingPlan::Dial
        ));
    }

    #[test]
    fn a_refusal_holds_for_its_wait_and_the_last_good_listing_stands_in() {
        let memory = OwnListingMemory::default();
        let t0 = Utc::now();
        memory.listed(key(), vec![tool("acme.read")], t0);
        let t1 = t0 + chrono::Duration::minutes(5);
        let kept = memory.refused(key(), &limited(Some(120)), t1);
        assert_eq!(kept.map(|(_, at)| at), Some(t0));
        match memory.plan(&key(), t1 + chrono::Duration::seconds(20)) {
            ListingPlan::Held { refusal, last_good } => {
                assert_eq!(refusal.retry_after_seconds, Some(100));
                assert_eq!(last_good.map(|(_, at)| at), Some(t0));
            }
            other => panic!("not held: {other:?}"),
        }
        assert!(matches!(
            memory.plan(&key(), t1 + chrono::Duration::seconds(121)),
            ListingPlan::Dial
        ));
    }

    #[test]
    fn a_rate_limit_without_a_wait_holds_briefly_and_another_refusal_not_at_all() {
        let memory = OwnListingMemory::default();
        let t0 = Utc::now();
        assert!(memory.refused(key(), &limited(None), t0).is_none());
        assert!(matches!(
            memory.plan(&key(), t0 + chrono::Duration::seconds(29)),
            ListingPlan::Held { .. }
        ));
        assert!(matches!(
            memory.plan(&key(), t0 + chrono::Duration::seconds(31)),
            ListingPlan::Dial
        ));
        let upstream = super::super::gateway::ListingRefusal {
            code: "UPSTREAM_UNAVAILABLE".to_string(),
            message: "down".to_string(),
            retry_after_seconds: None,
        };
        memory.refused(key(), &upstream, t0);
        assert!(matches!(memory.plan(&key(), t0), ListingPlan::Dial));
    }

    /// A server that asks for the longest wait there is is held, and the
    /// memory goes on answering.
    #[test]
    fn the_longest_wait_a_server_can_ask_for_holds_it() {
        for wait in [i64::MAX as u64, u64::MAX] {
            let memory = OwnListingMemory::default();
            let t0 = Utc::now();
            assert!(memory.refused(key(), &limited(Some(wait)), t0).is_none());
            assert!(
                matches!(
                    memory.plan(&key(), t0 + chrono::Duration::days(365)),
                    ListingPlan::Held { .. }
                ),
                "{wait}"
            );
        }
    }

    #[test]
    fn a_listing_older_than_a_day_does_not_stand_in() {
        let memory = OwnListingMemory::default();
        let t0 = Utc::now();
        memory.listed(key(), vec![tool("acme.read")], t0);
        assert!(memory
            .refused(key(), &limited(Some(5)), t0 + chrono::Duration::hours(25))
            .is_none());
    }
}
