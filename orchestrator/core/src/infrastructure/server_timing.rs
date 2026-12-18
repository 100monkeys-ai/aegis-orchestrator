// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `Server-Timing` for a request: where its time went, stage by stage.
//!
//! Added 2026-12-13 to find a ~0.7 s floor on an empty approvals read. The
//! request authentication stack (`apply_request_auth_layers` in the daemon)
//! opens a recorder for every request with [`server_timing_layer`], and closes
//! one stage after each of its layers with [`mark_auth`], [`mark_tier`] and
//! [`mark_tenant`]. A handler records its own stages with [`record`] and
//! [`close_handler`], and asks for the header with [`publish`].
//!
//! **What reaches the caller.** The header is written only when the request
//! was authenticated (a `UserIdentity` was on it after the IAM layer) and its
//! handler published it. It carries the fixed stage labels below and their
//! durations in milliseconds, nothing else: no names, ids or paths.
//!
//! Recording outside a request's recorder (a background task, a test that
//! calls a repository directly) does nothing.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::Next;
use axum::response::Response;

use crate::domain::iam::UserIdentity;

/// The IAM layer: the bearer's validation.
pub const AUTH: &str = "auth";
/// The person-tier hold.
pub const TIER: &str = "tier";
/// The tenant context: the workspace's resolution and its checks.
pub const TENANT: &str = "tenant";
/// The handler's own work, less [`DECRYPT`].
pub const QUERY: &str = "query";
/// Opening sealed fields through Transit.
pub const DECRYPT: &str = "decrypt";
/// The whole request, as the layer saw it.
pub const TOTAL: &str = "total";

#[derive(Debug)]
struct Timing {
    start: Instant,
    last: Instant,
    stages: Vec<(&'static str, Duration)>,
    authenticated: bool,
    published: bool,
}

impl Timing {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            last: now,
            stages: Vec::new(),
            authenticated: false,
            published: false,
        }
    }

    fn add(&mut self, stage: &'static str, duration: Duration) {
        match self.stages.iter_mut().find(|(label, _)| *label == stage) {
            Some((_, sum)) => *sum += duration,
            None => self.stages.push((stage, duration)),
        }
    }

    fn stage(&self, stage: &str) -> Duration {
        self.stages
            .iter()
            .find(|(label, _)| *label == stage)
            .map(|(_, duration)| *duration)
            .unwrap_or_default()
    }

    /// The header's value, or `None` when it is not to be written.
    fn header(&self, total: Duration) -> Option<String> {
        if !(self.authenticated && self.published) {
            return None;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let mut entries: Vec<String> = self
            .stages
            .iter()
            .map(|(label, duration)| format!("{label};dur={:.1}", ms(*duration)))
            .collect();
        entries.push(format!("{TOTAL};dur={:.1}", ms(total)));
        Some(entries.join(", "))
    }
}

tokio::task_local! {
    static TIMING: Arc<Mutex<Timing>>;
}

fn with<R>(f: impl FnOnce(&mut Timing) -> R) -> Option<R> {
    TIMING
        .try_with(|timing| {
            let mut timing = timing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&mut timing)
        })
        .ok()
}

/// Close the stage that began at the previous mark (or at the request's
/// start) and name it `stage`.
pub fn mark(stage: &'static str) {
    with(|timing| {
        let now = Instant::now();
        let since = now - timing.last;
        timing.add(stage, since);
        timing.last = now;
    });
}

/// Add `duration` to `stage`. A stage recorded twice is summed.
pub fn record(stage: &'static str, duration: Duration) {
    with(|timing| timing.add(stage, duration));
}

/// Close a handler that began at `began`: its time less what it spent in
/// [`DECRYPT`] is recorded as [`QUERY`], and the header is published.
pub fn close_handler(began: Instant) {
    with(|timing| {
        let decrypt = timing.stage(DECRYPT);
        timing.add(QUERY, began.elapsed().saturating_sub(decrypt));
        timing.published = true;
        timing.last = Instant::now();
    });
}

/// Ask for the header on this request's response.
pub fn publish() {
    with(|timing| timing.published = true);
}

/// The outermost layer: opens the request's recorder and writes the header
/// on the way out when the request was authenticated and published it.
pub async fn server_timing_layer(request: Request, next: Next) -> Response {
    let timing = Arc::new(Mutex::new(Timing::new(Instant::now())));
    let mut response = TIMING.scope(timing.clone(), next.run(request)).await;
    let timing = timing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(value) = timing.header(timing.start.elapsed()) {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().append("server-timing", value);
        }
    }
    response
}

/// Inside the IAM layer: closes [`AUTH`], and notes whether the request is
/// authenticated.
pub async fn mark_auth(request: Request, next: Next) -> Response {
    mark(AUTH);
    if request.extensions().get::<UserIdentity>().is_some() {
        with(|timing| timing.authenticated = true);
    }
    next.run(request).await
}

/// Inside the person-tier hold: closes [`TIER`].
pub async fn mark_tier(request: Request, next: Next) -> Response {
    mark(TIER);
    next.run(request).await
}

/// Inside the tenant context: closes [`TENANT`].
pub async fn mark_tenant(request: Request, next: Next) -> Response {
    mark(TENANT);
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing(authenticated: bool, published: bool) -> Timing {
        let mut timing = Timing::new(Instant::now());
        timing.authenticated = authenticated;
        timing.published = published;
        timing.add(AUTH, Duration::from_micros(1_300));
        timing.add(QUERY, Duration::from_millis(40));
        timing
    }

    #[test]
    fn the_header_is_written_only_for_an_authenticated_published_request() {
        let total = Duration::from_millis(50);
        assert_eq!(timing(false, true).header(total), None);
        assert_eq!(timing(true, false).header(total), None);
        assert_eq!(
            timing(true, true).header(total).as_deref(),
            Some("auth;dur=1.3, query;dur=40.0, total;dur=50.0")
        );
    }

    #[test]
    fn a_stage_recorded_twice_is_summed_in_its_first_place() {
        let mut timing = timing(true, true);
        timing.add(DECRYPT, Duration::from_millis(5));
        timing.add(AUTH, Duration::from_millis(1));
        assert_eq!(
            timing.header(Duration::from_millis(60)).as_deref(),
            Some("auth;dur=2.3, query;dur=40.0, decrypt;dur=5.0, total;dur=60.0")
        );
    }

    #[test]
    fn recording_outside_a_request_does_nothing() {
        mark(AUTH);
        record(DECRYPT, Duration::from_millis(1));
        close_handler(Instant::now());
        publish();
    }

    #[tokio::test]
    async fn a_handler_s_query_is_its_time_less_its_decrypt() {
        let recorder = Arc::new(Mutex::new(Timing::new(Instant::now())));
        TIMING
            .scope(recorder.clone(), async {
                let began = Instant::now();
                record(DECRYPT, Duration::from_secs(3600));
                close_handler(began);
            })
            .await;
        let timing = recorder.lock().unwrap();
        assert!(timing.published);
        assert_eq!(timing.stage(QUERY), Duration::ZERO, "{timing:?}");
        assert_eq!(timing.stage(DECRYPT), Duration::from_secs(3600));
    }
}
