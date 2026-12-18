// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Database timing histograms for the core's pool: how long a query waits
//! for a pooled connection, and how long a statement runs.
//!
//! sqlx reports both as tracing events: `sqlx::pool::acquire` with
//! `aquired_after_secs` (sic) for each acquire, and `sqlx::query` with
//! `elapsed_secs` for each statement. The core's pool asks for both at
//! TRACE (`server::core_pool_options`,
//! `server::pg_connect_options`), and [`db_timing_layer`], installed
//! beside the daemon's log output, turns them into:
//!
//! - `aegis_db_pool_acquire_duration_seconds`, no labels;
//! - `aegis_db_statement_duration_seconds`, labelled `operation`: `select`,
//!   `insert`, `update`, `delete` or `other`, from the statement's first word.
//!
//! Each member serves its own scrape, so the series are per member by the
//! scrape's `instance`. No statement text, table or parameter becomes a
//! label. The log output keeps its own filter, so these TRACE events are
//! never written to the log.

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::{Filtered, Targets};
use tracing_subscriber::layer::{Context, Layer};

/// The statement-time histogram.
pub const STATEMENT_SECONDS: &str = "aegis_db_statement_duration_seconds";
/// The pool acquire-time histogram.
pub const ACQUIRE_SECONDS: &str = "aegis_db_pool_acquire_duration_seconds";

const QUERY_TARGET: &str = "sqlx::query";
const ACQUIRE_TARGET: &str = "sqlx::pool::acquire";

/// Records sqlx's acquire and statement timings as histograms.
pub struct DbTimingLayer;

/// The layer, filtered to sqlx's two timing targets at every level.
pub fn db_timing_layer<S>() -> Filtered<DbTimingLayer, Targets, S>
where
    S: Subscriber,
{
    DbTimingLayer.with_filter(
        Targets::new()
            .with_target(QUERY_TARGET, Level::TRACE)
            .with_target(ACQUIRE_TARGET, Level::TRACE),
    )
}

impl<S: Subscriber> Layer<S> for DbTimingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = TimingFields::default();
        event.record(&mut fields);
        match event.metadata().target() {
            QUERY_TARGET => {
                if let Some(seconds) = fields.elapsed_secs {
                    metrics::histogram!(STATEMENT_SECONDS, "operation" => fields.operation)
                        .record(seconds);
                }
            }
            ACQUIRE_TARGET => {
                if let Some(seconds) = fields.aquired_after_secs {
                    metrics::histogram!(ACQUIRE_SECONDS).record(seconds);
                }
            }
            _ => {}
        }
    }
}

/// The fields of sqlx's timing events this layer reads.
struct TimingFields {
    elapsed_secs: Option<f64>,
    aquired_after_secs: Option<f64>,
    operation: &'static str,
}

impl Default for TimingFields {
    fn default() -> Self {
        Self {
            elapsed_secs: None,
            aquired_after_secs: None,
            operation: "other",
        }
    }
}

/// A statement's operation, from the first word of its summary.
fn operation(summary: &str) -> &'static str {
    let first = summary.split_whitespace().next().unwrap_or_default();
    ["select", "insert", "update", "delete"]
        .into_iter()
        .find(|op| first.eq_ignore_ascii_case(op))
        .unwrap_or("other")
}

impl Visit for TimingFields {
    fn record_f64(&mut self, field: &Field, value: f64) {
        match field.name() {
            "elapsed_secs" => self.elapsed_secs = Some(value),
            "aquired_after_secs" => self.aquired_after_secs = Some(value),
            _ => {}
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "summary" {
            self.operation = operation(value);
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

#[cfg(test)]
#[path = "db_timing_tests.rs"]
mod tests;
