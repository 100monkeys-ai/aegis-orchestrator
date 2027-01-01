// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The teams whose billing Stripe has not confirmed yet, in PostgreSQL
//! (`pending_team_bills`; ADR-111, DEC-111 clauses 1 and 4): written by the
//! transaction that stores a join or a removal ([`store_seats`]) or deletes
//! the team ([`owe_end`]), claimed with `FOR UPDATE SKIP LOCKED` by any
//! node's drain.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::application::team_bill_outbox::{PendingTeamBill, TeamBillQueue};
use crate::domain::team::TeamId;
use crate::domain::tenant::TenantId;

/// One change of a team's members at a time: a second one waits here, and
/// then counts what the first stored.
pub const LOCK_SQL: &str = "SELECT 1 FROM teams WHERE id = $1 FOR NO KEY UPDATE";

/// The active members, stored as the seat count of the team's subscription
/// when it has one.
pub const COUNT_SQL: &str = "UPDATE tenant_subscriptions s \
     SET updated_at = now(), seat_count = (SELECT COUNT(*)::INT FROM team_memberships m \
                                           WHERE m.team_id = t.id AND m.status = 'active') \
     FROM teams t WHERE t.id = $1 AND s.tenant_id = t.tenant_id";

/// One row for a team. A row that waits already takes a new id and is due at
/// once; a claim on it stands until it runs out, so the bill being sent now
/// is not sent beside another, and finishing it does not remove this one. A
/// team with no running Stripe subscription owes nothing.
pub const ENQUEUE_SQL: &str = "INSERT INTO pending_team_bills (tenant_id, owner_user_id) \
     SELECT t.tenant_id, t.owner_user_id \
     FROM teams t JOIN tenant_subscriptions s ON s.tenant_id = t.tenant_id \
     WHERE t.id = $1 AND s.stripe_subscription_id IS NOT NULL AND s.status <> 'canceled' \
     ON CONFLICT (tenant_id) DO UPDATE SET id = gen_random_uuid(), enqueued_at = now(), \
     attempts = 0, next_attempt_at = now(), last_error = NULL";

/// The end of a deleted team's billing, as [`ENQUEUE_SQL`] owes a bill: when
/// the team or its owner, the tenants of `$3`, has a running Stripe
/// subscription.
pub const ENQUEUE_END_SQL: &str = "INSERT INTO pending_team_bills (tenant_id, owner_user_id) \
     SELECT $1::TEXT, $2::TEXT \
     WHERE EXISTS (SELECT 1 FROM tenant_subscriptions s WHERE s.tenant_id = ANY($3) \
                   AND s.stripe_subscription_id IS NOT NULL AND s.status <> 'canceled') \
     ON CONFLICT (tenant_id) DO UPDATE SET id = gen_random_uuid(), enqueued_at = now(), \
     attempts = 0, next_attempt_at = now(), last_error = NULL";

/// The bills of a team that was just handed over: its row names the new
/// owner, and `$2`, who owned it, is added to those still to be settled.
/// Otherwise as [`ENQUEUE_SQL`], and always owed: whether anybody has a
/// subscription to change is asked when it is sent.
pub const ENQUEUE_HANDOVER_SQL: &str =
    "INSERT INTO pending_team_bills AS p (tenant_id, owner_user_id, former_owners) \
     SELECT t.tenant_id, t.owner_user_id, ARRAY[$2::TEXT] FROM teams t WHERE t.id = $1 \
     ON CONFLICT (tenant_id) DO UPDATE SET id = gen_random_uuid(), enqueued_at = now(), \
     attempts = 0, next_attempt_at = now(), last_error = NULL, \
     owner_user_id = EXCLUDED.owner_user_id, \
     former_owners = array_append(array_remove(p.former_owners, $2::TEXT), $2::TEXT)";

pub const CLAIM_SQL: &str = "UPDATE pending_team_bills p \
     SET claimed_by = $1, claimed_until = $2 + make_interval(secs => $4), attempts = p.attempts + 1 \
     FROM (SELECT tenant_id FROM pending_team_bills \
           WHERE next_attempt_at <= $2 AND (claimed_until IS NULL OR claimed_until < $2) \
           ORDER BY next_attempt_at, enqueued_at LIMIT $3 FOR UPDATE SKIP LOCKED) due \
     WHERE p.tenant_id = due.tenant_id \
     RETURNING p.id, p.tenant_id, p.owner_user_id, p.former_owners, p.attempts - 1 AS attempts";

pub const COMPLETE_SQL: &str = "DELETE FROM pending_team_bills WHERE id = $1";

pub const RETRY_LATER_SQL: &str = "UPDATE pending_team_bills \
     SET claimed_by = NULL, claimed_until = NULL, next_attempt_at = $3, last_error = $2 \
     WHERE id = $1";

/// Hold the members of `team` until the caller's transaction ends. Taken
/// before they are changed.
pub async fn lock_members(conn: &mut PgConnection, team: &TeamId) -> Result<(), sqlx::Error> {
    sqlx::query(LOCK_SQL).bind(team.0).execute(conn).await?;
    Ok(())
}

/// Store how many seats `team` uses now, and owe the bill for them, in the
/// caller's transaction.
pub async fn store_seats(conn: &mut PgConnection, team: &TeamId) -> Result<(), sqlx::Error> {
    sqlx::query(COUNT_SQL)
        .bind(team.0)
        .execute(&mut *conn)
        .await?;
    sqlx::query(ENQUEUE_SQL).bind(team.0).execute(conn).await?;
    Ok(())
}

/// Owe the end of every charge for a team, in the transaction that deletes
/// it. `tenant` and `owner_user_id` are the deleted row's.
pub async fn owe_end(
    conn: &mut PgConnection,
    tenant: &str,
    owner_user_id: &str,
) -> Result<(), sqlx::Error> {
    let mut payers = vec![tenant.to_string()];
    if let Ok(owner) = TenantId::for_consumer_user(owner_user_id) {
        payers.push(owner.as_str().to_string());
    }
    sqlx::query(ENQUEUE_END_SQL)
        .bind(tenant)
        .bind(owner_user_id)
        .bind(payers)
        .execute(conn)
        .await?;
    Ok(())
}

/// Owe both bills of a handover, in the transaction that stored it: the team
/// has its new owner by now, and `former_owner` is who it left.
pub async fn owe_handover(
    conn: &mut PgConnection,
    team: &TeamId,
    former_owner: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(ENQUEUE_HANDOVER_SQL)
        .bind(team.0)
        .bind(former_owner)
        .execute(conn)
        .await?;
    Ok(())
}

pub struct PgTeamBillQueue {
    pool: PgPool,
}

impl PgTeamBillQueue {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl TeamBillQueue for PgTeamBillQueue {
    async fn claim(
        &self,
        node: &str,
        limit: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Vec<PendingTeamBill>> {
        let rows = sqlx::query(CLAIM_SQL)
            .bind(node)
            .bind(now)
            .bind(limit)
            .bind(lease.as_secs_f64())
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| {
                Ok(PendingTeamBill {
                    id: r.get("id"),
                    tenant_id: TenantId::from_string(r.get("tenant_id"))?,
                    owner_user_id: r.get("owner_user_id"),
                    former_owners: r.get("former_owners"),
                    attempts: r.get("attempts"),
                })
            })
            .collect()
    }

    async fn complete(&self, id: Uuid) -> anyhow::Result<()> {
        sqlx::query(COMPLETE_SQL)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn retry_later(&self, id: Uuid, error: &str, next: DateTime<Utc>) -> anyhow::Result<()> {
        sqlx::query(RETRY_LATER_SQL)
            .bind(id)
            .bind(error)
            .bind(next)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn owe(&self, team: &TeamId) -> anyhow::Result<()> {
        sqlx::query(ENQUEUE_SQL)
            .bind(team.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
