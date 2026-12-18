// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # AegisFSAL's read cache of the SeaweedFS filer's metadata (ADR-036)
//!
//! A checkout through AegisFSAL asks the filer about 41 times per file, and
//! three quarters of the filer store's operations behind those requests are
//! lookups (storage-faults, ADR-036 Updates, 2026-12-13: the re-clone of
//! 07676368 made 29,693 store `find`s and 10,303 `prefixList`s for about 670
//! files). This cache answers the repeated ones from memory: an entry's
//! metadata (present, or known absent) and a directory's listing, by path.
//!
//! ## Rules
//!
//! - **Disposable and in memory only.** Nothing here is ever written to the
//!   node's disk; the filer is the only record. The cache is rebuilt from the
//!   filer by use, and losing it loses nothing but speed.
//! - **Used only while it is kept current.** The adapter follows the filer's
//!   metadata events (`SubscribeMetadata`, every filer's mutations) and
//!   invalidates the paths each event names. While that subscription is not
//!   established the cache is *not live*: it answers nothing, stores nothing,
//!   and is emptied, because events may have been missed.
//! - **Read your own writes.** Every mutation the adapter makes invalidates
//!   its paths when the filer acknowledges it, before the call returns.
//! - **No stale fill.** A reader takes a [`Ticket`] before it asks the filer
//!   and stores the answer only if no invalidation touching that path (the
//!   path itself, or a directory above it moved or deleted) has happened
//!   since. An answer fetched before a mutation and stored after its
//!   invalidation would otherwise outlive it. When the record of recent
//!   invalidations no longer reaches back to the ticket, the answer is not
//!   stored.
//! - **Bounded.** Entries and listings are each held in an LRU of fixed
//!   capacity; a listing longer than [`MAX_LISTING_LEN`] is not held.
//!
//! A mutation made through another core reaches this cache when its event
//! arrives (milliseconds); within one core, at once. ADR-036 Updates'
//! design note sets the routing that closes the cross-core window.

use std::collections::VecDeque;
use std::num::NonZeroUsize;

use lru::LruCache;
use parking_lot::Mutex;

/// Entries held at most.
pub(crate) const ENTRY_CAPACITY: usize = 65_536;
/// Listings held at most.
pub(crate) const LISTING_CAPACITY: usize = 2_048;
/// A listing with more names than this is not held.
pub(crate) const MAX_LISTING_LEN: usize = 4_096;
/// Invalidations remembered for the no-stale-fill check.
pub(crate) const RECENT_INVALIDATIONS: usize = 8_192;

/// What the filer said of a path: its entry, or that it has none.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cached<E> {
    Present(E),
    Absent,
}

/// Taken before a read of the filer; an answer is stored only against it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Ticket(u64);

#[derive(Debug)]
struct Invalidation {
    seq: u64,
    path: String,
    /// The path's whole tree (a directory moved or deleted).
    tree: bool,
}

struct Inner<E, L> {
    live: bool,
    seq: u64,
    /// Every answer older than this is refused (the cache was emptied).
    floor: u64,
    entries: LruCache<String, Cached<E>>,
    listings: LruCache<String, Vec<L>>,
    recent: VecDeque<Invalidation>,
}

/// The cache. `E` is an entry's metadata, `L` one name of a listing.
pub(crate) struct MetadataCache<E, L> {
    inner: Mutex<Inner<E, L>>,
}

fn parent_of(path: &str) -> &str {
    match path.trim_end_matches('/').rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn normalized(path: &str) -> &str {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        "/"
    } else {
        p
    }
}

/// `path` is `root` or lies under it.
fn within(path: &str, root: &str) -> bool {
    root == "/"
        || path == root
        || (path.len() > root.len()
            && path.starts_with(root)
            && path.as_bytes()[root.len()] == b'/')
}

impl<E: Clone, L: Clone> MetadataCache<E, L> {
    pub(crate) fn new() -> Self {
        Self::with_capacity(ENTRY_CAPACITY, LISTING_CAPACITY)
    }

    pub(crate) fn with_capacity(entries: usize, listings: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                live: false,
                seq: 0,
                floor: 0,
                entries: LruCache::new(NonZeroUsize::new(entries.max(1)).unwrap()),
                listings: LruCache::new(NonZeroUsize::new(listings.max(1)).unwrap()),
                recent: VecDeque::new(),
            }),
        }
    }

    /// Whether the cache is kept current and so answers.
    pub(crate) fn is_live(&self) -> bool {
        self.inner.lock().live
    }

    /// Live once the subscription is established; not live, and emptied,
    /// when it ends.
    pub(crate) fn set_live(&self, live: bool) {
        let mut inner = self.inner.lock();
        Self::empty(&mut inner);
        inner.live = live;
    }

    fn empty(inner: &mut Inner<E, L>) {
        inner.entries.clear();
        inner.listings.clear();
        inner.recent.clear();
        inner.seq += 1;
        inner.floor = inner.seq;
    }

    pub(crate) fn ticket(&self) -> Ticket {
        Ticket(self.inner.lock().seq)
    }

    pub(crate) fn entry(&self, path: &str) -> Option<Cached<E>> {
        let mut inner = self.inner.lock();
        if !inner.live {
            return None;
        }
        inner.entries.get(normalized(path)).cloned()
    }

    pub(crate) fn listing(&self, dir: &str) -> Option<Vec<L>> {
        let mut inner = self.inner.lock();
        if !inner.live {
            return None;
        }
        inner.listings.get(normalized(dir)).cloned()
    }

    /// Whether an answer for `path` read under `ticket` may be stored.
    fn fresh(inner: &Inner<E, L>, path: &str, ticket: Ticket) -> bool {
        if !inner.live || ticket.0 < inner.floor {
            return false;
        }
        // The record must reach back to the ticket: the oldest invalidation
        // remembered must be no later than the first one after it.
        if let Some(oldest) = inner.recent.front() {
            if oldest.seq > ticket.0 + 1 && inner.recent.len() >= RECENT_INVALIDATIONS {
                return false;
            }
        }
        !inner
            .recent
            .iter()
            .rev()
            .take_while(|i| i.seq > ticket.0)
            .any(|i| {
                if i.tree {
                    within(path, &i.path)
                } else {
                    i.path == path
                }
            })
    }

    pub(crate) fn put_entry(&self, path: &str, value: Cached<E>, ticket: Ticket) {
        let path = normalized(path);
        let mut inner = self.inner.lock();
        if Self::fresh(&inner, path, ticket) {
            inner.entries.put(path.to_string(), value);
        }
    }

    pub(crate) fn put_listing(&self, dir: &str, names: Vec<L>, ticket: Ticket) {
        if names.len() > MAX_LISTING_LEN {
            return;
        }
        let dir = normalized(dir);
        let mut inner = self.inner.lock();
        if Self::fresh(&inner, dir, ticket) {
            inner.listings.put(dir.to_string(), names);
        }
    }

    fn record(inner: &mut Inner<E, L>, path: &str, tree: bool) {
        inner.seq += 1;
        let seq = inner.seq;
        inner.recent.push_back(Invalidation {
            seq,
            path: path.to_string(),
            tree,
        });
        while inner.recent.len() > RECENT_INVALIDATIONS {
            inner.recent.pop_front();
        }
    }

    /// `path` changed (made, written, removed, or a name of a rename): its
    /// entry, its own listing if it is a directory, and its parent's listing
    /// go.
    pub(crate) fn invalidate(&self, path: &str) {
        let path = normalized(path);
        let parent = parent_of(path);
        let mut inner = self.inner.lock();
        inner.entries.pop(path);
        inner.listings.pop(path);
        inner.listings.pop(parent);
        Self::record(&mut inner, path, false);
        // The parent's listing is filled under its own path.
        Self::record(&mut inner, parent, false);
    }

    /// The directory `path` was moved or deleted: everything at or under it
    /// goes, and its parent's listing.
    pub(crate) fn invalidate_tree(&self, path: &str) {
        let path = normalized(path);
        let parent = parent_of(path);
        let mut inner = self.inner.lock();
        let entries: Vec<String> = inner
            .entries
            .iter()
            .filter(|(k, _)| within(k, path))
            .map(|(k, _)| k.clone())
            .collect();
        for k in entries {
            inner.entries.pop(&k);
        }
        let listings: Vec<String> = inner
            .listings
            .iter()
            .filter(|(k, _)| within(k, path))
            .map(|(k, _)| k.clone())
            .collect();
        for k in listings {
            inner.listings.pop(&k);
        }
        inner.listings.pop(parent);
        Self::record(&mut inner, path, true);
        Self::record(&mut inner, parent, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Cache = MetadataCache<u64, String>;

    fn live() -> Cache {
        let c = Cache::new();
        c.set_live(true);
        c
    }

    #[test]
    fn a_cache_that_is_not_live_answers_nothing_and_stores_nothing() {
        let c = Cache::new();
        let t = c.ticket();
        c.put_entry("/v/a", Cached::Present(1), t);
        c.put_listing("/v", vec!["a".into()], t);
        assert_eq!(c.entry("/v/a"), None);
        c.set_live(true);
        assert_eq!(c.entry("/v/a"), None, "nothing was stored while not live");
        assert_eq!(c.listing("/v"), None);
    }

    #[test]
    fn an_answer_stored_under_a_fresh_ticket_is_served() {
        let c = live();
        let t = c.ticket();
        c.put_entry("/v/a", Cached::Present(7), t);
        c.put_entry("/v/gone", Cached::Absent, t);
        c.put_listing("/v/", vec!["a".into()], t);
        assert_eq!(c.entry("/v/a"), Some(Cached::Present(7)));
        assert_eq!(
            c.entry("/v/gone"),
            Some(Cached::Absent),
            "a known absence is held"
        );
        assert_eq!(
            c.listing("/v"),
            Some(vec!["a".to_string()]),
            "a trailing slash is the same directory"
        );
    }

    #[test]
    fn losing_the_subscription_empties_the_cache() {
        let c = live();
        let t = c.ticket();
        c.put_entry("/v/a", Cached::Present(1), t);
        c.set_live(false);
        assert_eq!(c.entry("/v/a"), None);
        c.set_live(true);
        assert_eq!(
            c.entry("/v/a"),
            None,
            "events may have been missed: nothing survives"
        );
        c.put_entry("/v/a", Cached::Present(1), t);
        assert_eq!(
            c.entry("/v/a"),
            None,
            "an answer fetched before the gap is refused"
        );
    }

    #[test]
    fn an_answer_fetched_before_a_change_and_stored_after_it_is_refused() {
        let c = live();
        let t = c.ticket();
        // The filer answers the old entry; the change and its invalidation
        // land before the answer is stored.
        c.invalidate("/v/a");
        c.put_entry("/v/a", Cached::Present(1), t);
        assert_eq!(c.entry("/v/a"), None);
        let t2 = c.ticket();
        c.put_entry("/v/a", Cached::Present(2), t2);
        assert_eq!(
            c.entry("/v/a"),
            Some(Cached::Present(2)),
            "a ticket after the change stores"
        );
    }

    #[test]
    fn a_change_elsewhere_does_not_refuse_an_answer() {
        let c = live();
        let t = c.ticket();
        c.invalidate("/v/other/b");
        c.put_entry("/v/a", Cached::Present(1), t);
        assert_eq!(c.entry("/v/a"), Some(Cached::Present(1)));
    }

    #[test]
    fn a_change_drops_the_entry_and_the_parents_listing() {
        let c = live();
        let t = c.ticket();
        c.put_entry("/v/d/a", Cached::Absent, t);
        c.put_listing("/v/d", vec!["b".into()], t);
        c.put_listing("/v/e", vec!["c".into()], t);
        c.invalidate("/v/d/a");
        assert_eq!(c.entry("/v/d/a"), None);
        assert_eq!(c.listing("/v/d"), None, "the parent's listing changed");
        assert_eq!(
            c.listing("/v/e"),
            Some(vec!["c".to_string()]),
            "another directory's stays"
        );
    }

    #[test]
    fn a_listing_fetched_before_a_change_inside_it_is_refused() {
        let c = live();
        let t = c.ticket();
        c.invalidate("/v/d/new-file");
        c.put_listing("/v/d", vec![], t);
        assert_eq!(c.listing("/v/d"), None);
    }

    #[test]
    fn moving_a_directory_drops_its_whole_tree_and_refuses_answers_from_inside_it() {
        let c = live();
        let t = c.ticket();
        c.put_entry("/v/d", Cached::Present(1), t);
        c.put_entry("/v/d/x/y", Cached::Present(2), t);
        c.put_listing("/v/d/x", vec!["y".into()], t);
        c.put_entry("/v/dd", Cached::Present(3), t);
        c.put_listing("/v", vec!["d".into(), "dd".into()], t);
        c.invalidate_tree("/v/d");
        assert_eq!(c.entry("/v/d"), None);
        assert_eq!(c.entry("/v/d/x/y"), None);
        assert_eq!(c.listing("/v/d/x"), None);
        assert_eq!(c.listing("/v"), None, "the parent's listing changed");
        assert_eq!(
            c.entry("/v/dd"),
            Some(Cached::Present(3)),
            "a sibling sharing a prefix stays"
        );
        c.put_entry("/v/d/x/z", Cached::Present(4), t);
        assert_eq!(
            c.entry("/v/d/x/z"),
            None,
            "an answer from inside the old tree is refused"
        );
    }

    #[test]
    fn an_answer_older_than_the_record_of_invalidations_is_refused() {
        let c = live();
        let t = c.ticket();
        for i in 0..RECENT_INVALIDATIONS {
            c.invalidate(&format!("/v/other/{i}"));
        }
        c.put_entry("/v/a", Cached::Present(1), t);
        assert_eq!(
            c.entry("/v/a"),
            None,
            "the record no longer reaches the ticket"
        );
    }

    #[test]
    fn the_cache_holds_no_more_than_its_capacity() {
        let c: Cache = MetadataCache::with_capacity(2, 1);
        c.set_live(true);
        let t = c.ticket();
        for p in ["/a", "/b", "/c"] {
            c.put_entry(p, Cached::Absent, t);
        }
        assert_eq!(c.entry("/a"), None, "the least recently used went");
        assert_eq!(c.entry("/c"), Some(Cached::Absent));
        c.put_listing("/x", vec![], t);
        c.put_listing("/y", vec![], t);
        assert_eq!(c.listing("/x"), None);
    }

    #[test]
    fn a_very_long_listing_is_not_held() {
        let c = live();
        let t = c.ticket();
        c.put_listing(
            "/big",
            (0..=MAX_LISTING_LEN).map(|i| i.to_string()).collect(),
            t,
        );
        assert_eq!(c.listing("/big"), None);
    }

    #[test]
    fn the_root_is_its_own_parent() {
        assert_eq!(parent_of("/a"), "/");
        assert_eq!(parent_of("/a/b/"), "/a");
        assert!(within("/a/b", "/a"));
        assert!(!within("/ab", "/a"));
    }
}
