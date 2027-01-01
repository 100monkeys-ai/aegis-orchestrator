// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where the network layer's events go (AEGIS ADR-169 D11): each is
//! published on the event bus and is a log line, and where the node has a
//! database each is a row of `network_events`.
//!
//! The network layer records an event from inside a connection and waits for
//! no database: the rows wait in a queue that a writer of its own empties,
//! in the order recorded. The queue has an end ([`MOST_WAITING`]). An event
//! that finds it full, or that the database refuses, is published and logged
//! all the same; its row is not written, which is counted
//! (`aegis_network_events_not_stored_total`) and logged as an error.

use crate::domain::network_event::{NetworkEvent, NetworkEventSink};
use crate::infrastructure::event_bus::EventBus;
use serde_json::Value;
use sqlx::postgres::PgPool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tracing::{error, info};

/// How many events wait for the database at most.
pub const MOST_WAITING: usize = 16_384;

pub const STORE_NETWORK_EVENT_SQL: &str = r#"
INSERT INTO network_events
    (tenant_id, execution_id, state_name, container_role, workload_identity,
     kind, host, port, occurred_at, event)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
"#;

/// The [`NetworkEventSink`] of a node: the event bus, the log, and
/// `network_events`.
pub struct RecordedNetworkEvents {
    bus: EventBus,
    /// The queue to the writer; `None` on a node with no database.
    rows: Option<mpsc::Sender<NetworkEvent>>,
    not_stored: Arc<AtomicU64>,
}

impl RecordedNetworkEvents {
    /// Published on `bus`, and stored through `pool` where there is one.
    /// With a pool this starts the writer, so it is called inside the
    /// runtime.
    pub fn new(bus: EventBus, pool: Option<PgPool>) -> Self {
        let not_stored = Arc::new(AtomicU64::new(0));
        let rows = pool.map(|pool| {
            let (rows, waiting) = mpsc::channel(MOST_WAITING);
            tokio::spawn(write_rows(pool, waiting, not_stored.clone()));
            rows
        });
        Self {
            bus,
            rows,
            not_stored,
        }
    }

    /// How many events have no row, since this was made.
    pub fn not_stored(&self) -> u64 {
        self.not_stored.load(Ordering::Relaxed)
    }
}

impl NetworkEventSink for RecordedNetworkEvents {
    fn record(&self, event: NetworkEvent) {
        let context = event.context();
        info!(
            kind = event.kind(),
            tenant_id = %context.tenant_id,
            execution_id = %context.execution_id,
            state_name = ?context.state_name,
            container_role = %context.container_role,
            event = ?event,
            "network layer event"
        );
        if let Some(rows) = &self.rows {
            if let Err(e) = rows.try_send(event.clone()) {
                let why = match e {
                    TrySendError::Full(_) => "the queue to the database is full",
                    TrySendError::Closed(_) => "the writer to the database has ended",
                };
                lost(&self.not_stored, &event, why);
            }
        }
        self.bus.publish_network_event(event);
    }
}

/// Count and say that `event` has no row.
fn lost(not_stored: &AtomicU64, event: &NetworkEvent, why: &str) {
    not_stored.fetch_add(1, Ordering::Relaxed);
    metrics::counter!("aegis_network_events_not_stored_total").increment(1);
    error!(
        kind = event.kind(),
        execution_id = %event.context().execution_id,
        why,
        "A network layer event was not stored in network_events"
    );
}

/// Write each waiting event, in the order recorded, until the last sender
/// is gone.
async fn write_rows(
    pool: PgPool,
    mut waiting: mpsc::Receiver<NetworkEvent>,
    not_stored: Arc<AtomicU64>,
) {
    while let Some(event) = waiting.recv().await {
        if let Err(e) = store(&pool, &event).await {
            lost(&not_stored, &event, &e.to_string());
        }
    }
}

/// Write `event` as a row of `network_events`.
pub async fn store(pool: &PgPool, event: &NetworkEvent) -> Result<(), sqlx::Error> {
    let context = event.context();
    let whole = serde_json::to_value(event).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    sqlx::query(STORE_NETWORK_EVENT_SQL)
        .bind(held(&context.tenant_id))
        .bind(context.execution_id)
        .bind(context.state_name.as_deref().map(held))
        .bind(held(&context.container_role))
        .bind(context.workload_identity.as_deref().map(held))
        .bind(event.kind())
        .bind(event.host().map(held))
        .bind(event.port().map(i32::from))
        .bind(event.at())
        .bind(held_json(whole))
        .execute(pool)
        .await?;
    Ok(())
}

/// `text` as PostgreSQL holds it: it takes no NUL in a text, and a container
/// chooses the names it asks for.
fn held(text: &str) -> String {
    text.replace('\0', "\u{fffd}")
}

/// `value` with every text and name as [`held`] gives it.
fn held_json(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(held(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(held_json).collect()),
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(name, value)| (held(&name), held_json(value)))
                .collect(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::held_json;
    use serde_json::json;

    #[test]
    fn a_nul_is_replaced_wherever_a_text_holds_one() {
        let held = held_json(json!({ "host": "a\u{0}b", "list": ["\u{0}", 1], "at": null }));
        assert_eq!(
            held,
            json!({ "host": "a\u{fffd}b", "list": ["\u{fffd}", 1], "at": null })
        );
    }
}
