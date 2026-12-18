// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The core's pool timings reach the scrape as histograms, and its TRACE
//! events stay out of the log. Each test installs, as its thread's default,
//! the subscriber the daemon installs (the log output under its own
//! `info` filter, beside [`db_timing_layer`]) and a thread-local Prometheus
//! recorder, then reads the scrape.

use super::{db_timing_layer, ACQUIRE_SECONDS, STATEMENT_SECONDS};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use tracing::dispatcher::Dispatch;
use tracing::subscriber::NoSubscriber;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{EnvFilter, Layer};

#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Write for Written {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `body` under the daemon's subscriber and a local recorder; answers
/// the scrape and what the log output wrote.
async fn observed<F, Fut>(body: F) -> (String, String)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // A second registered dispatcher, so a callsite first reached on another
    // thread keeps its interest for this one (see `test_log_capture`).
    let _second = Dispatch::new(NoSubscriber::default());
    let written = Written::default();
    let writer = written.clone();
    let log = tracing_subscriber::fmt::layer()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_filter(EnvFilter::new("info"));
    let subscriber = tracing_subscriber::registry()
        .with(log)
        .with(db_timing_layer());
    let recorder = PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Suffix("_duration_seconds".to_string()),
            &[0.1, 1.0],
        )
        .unwrap()
        .build_recorder();
    let handle: PrometheusHandle = recorder.handle();
    {
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let _subscriber = tracing::subscriber::set_default(subscriber);
        body().await;
    }
    let log = String::from_utf8_lossy(&written.0.lock().unwrap()).into_owned();
    (handle.render(), log)
}

/// The value of the sample `name` whose label set is exactly `labels`.
fn sample(scrape: &str, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
    let want: BTreeMap<String, String> = labels
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    scrape.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?;
        let (set, value) = match rest.strip_prefix('{') {
            Some(rest) => rest.split_once("} ")?,
            None => ("", rest.strip_prefix(' ')?),
        };
        let got: BTreeMap<String, String> = set
            .split(',')
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (k.to_string(), v.trim_matches('"').to_string()))
            .collect();
        (got == want).then(|| value.trim().parse().ok())?
    })
}

/// sqlx's events, as sqlx emits them, become the two histograms: the
/// statement's operation from its first word, any other first word
/// `other`; nothing reaches the log.
#[tokio::test]
async fn sqlx_timing_events_become_histograms_and_stay_out_of_the_log() {
    let (scrape, log) = observed(|| async {
        tracing::event!(target: "sqlx::query", tracing::Level::TRACE,
            summary = "SELECT version FROM _sqlx_migrations", elapsed_secs = 0.004_f64, "");
        tracing::event!(target: "sqlx::query", tracing::Level::TRACE,
            summary = "insert into seal_sessions (id, …", elapsed_secs = 0.02_f64, "");
        tracing::event!(target: "sqlx::query", tracing::Level::TRACE,
            summary = "WITH due AS (SELECT …", elapsed_secs = 0.3_f64, "");
        tracing::event!(target: "sqlx::pool::acquire", tracing::Level::TRACE,
            aquired_after_secs = 0.0007_f64, "acquired connection");
    })
    .await;

    let count = format!("{STATEMENT_SECONDS}_count");
    assert_eq!(
        sample(&scrape, &count, &[("operation", "select")]),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        sample(&scrape, &count, &[("operation", "insert")]),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        sample(&scrape, &count, &[("operation", "other")]),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        sample(&scrape, &format!("{ACQUIRE_SECONDS}_count"), &[]),
        Some(1.0),
        "{scrape}"
    );
    assert!(
        !log.contains("seal_sessions") && !log.contains("acquired connection"),
        "the timing events reached the log:\n{log}"
    );
}

/// The core's pool, built as the daemon builds it, reports a real acquire
/// and a real statement against the test database.
#[tokio::test]
async fn the_core_pool_reports_its_acquires_and_statements() {
    let Some(url) = database_url() else {
        return;
    };
    let (scrape, _) = observed(|| async {
        let options = crate::daemon::server::pg_connect_options(
            &aegis_orchestrator_core::domain::secrets::SensitiveUrl::new(url),
        )
        .expect("the URL parses");
        let pool = crate::daemon::server::core_pool_options(1)
            .connect_with(options)
            .await
            .expect("the test database is reachable");
        let one: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(one, 1);
        pool.close().await;
    })
    .await;

    let selects = sample(
        &scrape,
        &format!("{STATEMENT_SECONDS}_count"),
        &[("operation", "select")],
    );
    assert!(
        selects.is_some_and(|n| n >= 1.0),
        "no select was timed:\n{scrape}"
    );
    let acquires = sample(&scrape, &format!("{ACQUIRE_SECONDS}_count"), &[]);
    assert!(
        acquires.is_some_and(|n| n >= 1.0),
        "no acquire was timed:\n{scrape}"
    );
}

/// The test's PostgreSQL (or PgBouncer); in CI one must be set.
fn database_url() -> Option<String> {
    for name in ["AEGIS_TEST_PGBOUNCER_URL", "AEGIS_TEST_POSTGRES_URL"] {
        if let Ok(url) = std::env::var(name) {
            if !url.is_empty() {
                return Some(url);
            }
        }
    }
    if std::env::var_os("CI").is_some() {
        panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach the database");
    }
    eprintln!("skipped: neither AEGIS_TEST_PGBOUNCER_URL nor AEGIS_TEST_POSTGRES_URL is set");
    None
}
