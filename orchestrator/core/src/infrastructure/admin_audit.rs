// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The one place a store that changes a record for an operator writes the
//! change's `admin_audit_log` row (AEGIS ADR-073, clause 10; migration 003).

use sqlx::PgConnection;

/// Append one row on `connection`, which is the transaction of the change
/// itself, so neither is kept without the other: who (`actor`, the caller's
/// subject), what (`action`), on what (`target`), and the record before and
/// after, absent where there was none or is none left.
pub async fn append_admin_audit(
    connection: &mut PgConnection,
    actor: &str,
    action: &str,
    target: &str,
    before: Option<serde_json::Value>,
    after: Option<serde_json::Value>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
         after_state) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(target)
    .bind(before)
    .bind(after)
    .execute(connection)
    .await?;
    Ok(())
}
