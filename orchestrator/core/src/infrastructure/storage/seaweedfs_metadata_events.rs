// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Keeping AegisFSAL's metadata cache current (ADR-036)
//!
//! [`follow_filer_events`] holds the filer's `SubscribeMetadata` stream,
//! which carries every filer's metadata mutations (SeaweedFS aggregates its
//! peers' logs), and invalidates the paths each event names in the cache
//! (`seaweedfs_metadata_cache`). The cache is live only while the stream is
//! held: when it ends or fails the cache goes not live, and so empty, and
//! the stream is opened again after a pause. SeaweedFS is used unmodified,
//! through its public gRPC API.
//!
//! The cache goes live when the stream starts, which is the filer's first
//! message: an event, or the idle heartbeat it sends within 5 s.
//!
//! The stream has its own channel, with no per-request timeout: the
//! channel `seaweedfs_chunks` holds times every call out at 30 s.

use std::sync::Weak;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tonic::transport::Endpoint;

use super::seaweedfs_chunks::filer_pb::seaweed_filer_client::SeaweedFilerClient;
use super::seaweedfs_chunks::filer_pb::{SubscribeMetadataRequest, SubscribeMetadataResponse};
use super::seaweedfs_metadata_cache::MetadataCache;

/// The pause before the stream is opened again, doubling to the most.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MOST: Duration = Duration::from_secs(30);

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Invalidate every path `response` (and the batch it carries) names: an
/// entry's old name and its new one, and a directory's whole tree when it
/// was moved or deleted.
pub(crate) fn apply_event<E: Clone, L: Clone>(
    cache: &MetadataCache<E, L>,
    response: &SubscribeMetadataResponse,
) {
    if let Some(event) = &response.event_notification {
        let dir = response.directory.as_str();
        if let Some(old) = &event.old_entry {
            let path = join(dir, &old.name);
            if old.is_directory {
                cache.invalidate_tree(&path);
            } else {
                cache.invalidate(&path);
            }
        }
        if let Some(new) = &event.new_entry {
            let parent = if event.new_parent_path.is_empty() {
                dir
            } else {
                event.new_parent_path.as_str()
            };
            cache.invalidate(&join(parent, &new.name));
        }
    }
    for batched in &response.events {
        apply_event(cache, batched);
    }
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Follow the filer at `endpoint` (its gRPC, `http://host:port`) for as long
/// as the cache exists.
pub(crate) async fn follow_filer_events<E: Clone, L: Clone>(
    endpoint: String,
    cache: Weak<MetadataCache<E, L>>,
) {
    let filer = crate::infrastructure::log_sanitizer::sanitize_url(&endpoint);
    let client_id = (now_ns() as u64 % i32::MAX as u64) as i32;
    let mut epoch = 0i32;
    let mut pause = RETRY_FIRST;
    loop {
        epoch = epoch.wrapping_add(1);
        match subscribe(&endpoint, client_id, epoch).await {
            Ok(mut stream) => {
                let Some(live) = cache.upgrade() else { return };
                live.set_live(true);
                drop(live);
                tracing::info!(%filer, "following the filer's metadata events: AegisFSAL's read cache is live");
                pause = RETRY_FIRST;
                loop {
                    match stream.message().await {
                        Ok(Some(response)) => {
                            let Some(live) = cache.upgrade() else { return };
                            apply_event(&live, &response);
                        }
                        Ok(None) => {
                            tracing::warn!(%filer, "the filer ended its metadata events: the read cache is off until they resume");
                            break;
                        }
                        Err(status) => {
                            tracing::warn!(%filer, %status, "the filer's metadata events failed: the read cache is off until they resume");
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                tracing::debug!(%filer, error = %e, "the filer's metadata events could not be opened");
            }
        }
        let Some(live) = cache.upgrade() else { return };
        live.set_live(false);
        drop(live);
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RETRY_MOST);
    }
}

async fn subscribe(
    endpoint: &str,
    client_id: i32,
    client_epoch: i32,
) -> Result<tonic::Streaming<SubscribeMetadataResponse>, String> {
    let channel = Endpoint::from_shared(endpoint.to_string())
        .map_err(|e| e.to_string())?
        .connect_timeout(Duration::from_secs(5))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(10))
        .keep_alive_while_idle(true)
        .connect()
        .await
        .map_err(|e| e.to_string())?;
    // Everything from now on; the cache is empty, so nothing earlier matters.
    let request = SubscribeMetadataRequest {
        client_name: "aegis-fsal-read-cache".to_string(),
        path_prefix: "/".to_string(),
        since_ns: now_ns(),
        client_id,
        client_epoch,
        client_supports_batching: true,
        // The filer starts the stream (its headers) only with its first
        // message: an empty heartbeat every 5 s while nothing changes
        // (SeaweedFS `idleHeartbeatInterval`) starts it on an idle filer
        // too, and shows the stream is alive.
        client_supports_idle_heartbeat: true,
        ..Default::default()
    };
    SeaweedFilerClient::new(channel)
        .subscribe_metadata(request)
        .await
        .map(|r| r.into_inner())
        .map_err(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::seaweedfs_chunks::filer_pb::{Entry, EventNotification};
    use super::super::seaweedfs_metadata_cache::Cached;
    use super::*;

    type Cache = MetadataCache<u64, String>;

    fn filled(paths: &[&str], listings: &[&str]) -> Cache {
        let c = Cache::new();
        c.set_live(true);
        let t = c.ticket();
        for p in paths {
            c.put_entry(p, Cached::Present(1), t);
        }
        for l in listings {
            c.put_listing(l, vec![], t);
        }
        c
    }

    fn entry(name: &str, dir: bool) -> Option<Entry> {
        Some(Entry {
            name: name.to_string(),
            is_directory: dir,
            ..Default::default()
        })
    }

    fn event(
        directory: &str,
        old: Option<Entry>,
        new: Option<Entry>,
        new_parent: &str,
    ) -> SubscribeMetadataResponse {
        SubscribeMetadataResponse {
            directory: directory.to_string(),
            event_notification: Some(EventNotification {
                old_entry: old,
                new_entry: new,
                new_parent_path: new_parent.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_file_written_through_another_core_is_forgotten_with_its_directorys_listing() {
        let c = filled(&["/v/d/f", "/v/d/g"], &["/v/d"]);
        apply_event(&c, &event("/v/d", entry("f", false), entry("f", false), ""));
        assert_eq!(c.entry("/v/d/f"), None);
        assert_eq!(c.listing("/v/d"), None);
        assert_eq!(
            c.entry("/v/d/g"),
            Some(Cached::Present(1)),
            "a sibling stays"
        );
    }

    #[test]
    fn a_file_made_through_another_core_drops_a_remembered_absence() {
        let c = Cache::new();
        c.set_live(true);
        c.put_entry("/v/new", Cached::Absent, c.ticket());
        apply_event(&c, &event("/v", None, entry("new", false), ""));
        assert_eq!(c.entry("/v/new"), None);
    }

    #[test]
    fn a_rename_forgets_both_names_and_both_directories_listings() {
        let c = filled(&["/v/a/f", "/v/b/g"], &["/v/a", "/v/b"]);
        apply_event(
            &c,
            &event("/v/a", entry("f", false), entry("g", false), "/v/b"),
        );
        assert_eq!(c.entry("/v/a/f"), None);
        assert_eq!(c.entry("/v/b/g"), None);
        assert_eq!(c.listing("/v/a"), None);
        assert_eq!(c.listing("/v/b"), None);
    }

    #[test]
    fn a_directory_moved_or_deleted_forgets_its_whole_tree() {
        let c = filled(&["/v/d/x/y", "/v/dd"], &["/v/d/x"]);
        apply_event(&c, &event("/v", entry("d", true), None, ""));
        assert_eq!(c.entry("/v/d/x/y"), None);
        assert_eq!(c.listing("/v/d/x"), None);
        assert_eq!(c.entry("/v/dd"), Some(Cached::Present(1)));
    }

    #[test]
    fn a_batch_of_events_is_applied_whole() {
        let c = filled(&["/v/a", "/v/b"], &[]);
        let mut batch = event("/v", entry("a", false), None, "");
        batch.events.push(event("/v", entry("b", false), None, ""));
        apply_event(&c, &batch);
        assert_eq!(c.entry("/v/a"), None);
        assert_eq!(c.entry("/v/b"), None);
    }

    #[test]
    fn an_idle_heartbeat_changes_nothing() {
        let c = filled(&["/v/a"], &["/v"]);
        apply_event(&c, &SubscribeMetadataResponse::default());
        assert_eq!(c.entry("/v/a"), Some(Cached::Present(1)));
        assert_eq!(c.listing("/v"), Some(vec![]));
    }

    #[tokio::test]
    async fn without_a_filer_to_follow_the_cache_stays_off_and_the_follower_ends_with_it() {
        let cache = std::sync::Arc::new(Cache::new());
        let follower = tokio::spawn(follow_filer_events(
            "http://127.0.0.1:1".to_string(),
            std::sync::Arc::downgrade(&cache),
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!cache.is_live(), "no subscription, no cache");
        drop(cache);
        tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .expect("the follower ends once the cache is gone")
            .expect("the follower did not panic");
    }
}
