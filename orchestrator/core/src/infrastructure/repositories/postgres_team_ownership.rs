// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The offers of teams to their members, in PostgreSQL
//! (`team_ownership_offers`, migration 220; ADR-111, Update
//! `ownership-transfer-2026-12-31`).
//!
//! Whatever depends on the team or its members holds the team's row first,
//! as every change of members does, so an offer and a removal at the same
//! moment come one after the other.

use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use super::postgres_team_bill_queue::{lock_members, owe_handover};
use crate::domain::repository::RepositoryError;
use crate::domain::team::TeamId;
use crate::domain::team_ownership::{OfferStatus, OwnershipOffer, OwnershipOfferRepository};

/// Ends the offer that waits for a member whose membership ends.
const MEMBER_LEFT_SQL: &str = "UPDATE team_ownership_offers \
     SET status = 'member_left', closed_at = now() \
     WHERE team_id = $1 AND to_user_id = $2 AND status = 'pending'";

/// Whether the team is active and `$2`'s, and `$3` an active member of it.
const AS_OFFERED_SQL: &str = "SELECT EXISTS (SELECT 1 FROM teams t \
     JOIN team_memberships m ON m.team_id = t.id \
     WHERE t.id = $1 AND t.owner_user_id = $2 AND t.status = 'active' \
     AND m.user_id = $3 AND m.status = 'active')";

fn db(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

fn row_to_offer(row: &PgRow) -> Result<OwnershipOffer, RepositoryError> {
    let status: String = row.get("status");
    Ok(OwnershipOffer {
        id: row.get("id"),
        team_id: TeamId(row.get("team_id")),
        from_user_id: row.get("from_user_id"),
        to_user_id: row.get("to_user_id"),
        status: OfferStatus::from_str(&status).map_err(RepositoryError::Serialization)?,
        offered_at: row.get("offered_at"),
        expires_at: row.get("expires_at"),
        closed_at: row.get("closed_at"),
    })
}

/// End the offer of `team_id` to `user_id`, in the transaction that ends
/// their membership.
pub async fn end_for_member(
    conn: &mut PgConnection,
    team_id: &TeamId,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(MEMBER_LEFT_SQL)
        .bind(team_id.0)
        .bind(user_id)
        .execute(conn)
        .await?;
    Ok(())
}

async fn as_offered(
    conn: &mut PgConnection,
    offer: &OwnershipOffer,
) -> Result<bool, RepositoryError> {
    sqlx::query_scalar(AS_OFFERED_SQL)
        .bind(offer.team_id.0)
        .bind(&offer.from_user_id)
        .bind(&offer.to_user_id)
        .fetch_one(conn)
        .await
        .map_err(db)
}

pub struct PgOwnershipOfferRepository {
    pool: PgPool,
}

impl PgOwnershipOfferRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl OwnershipOfferRepository for PgOwnershipOfferRepository {
    async fn offer(
        &self,
        offer: &OwnershipOffer,
    ) -> Result<Option<Vec<OwnershipOffer>>, RepositoryError> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        lock_members(&mut tx, &offer.team_id).await.map_err(db)?;
        if !as_offered(&mut tx, offer).await? {
            return Ok(None);
        }
        let replaced = sqlx::query(
            "UPDATE team_ownership_offers SET status = 'replaced', closed_at = now() \
             WHERE team_id = $1 AND status = 'pending' \
             RETURNING id, team_id, from_user_id, to_user_id, status, offered_at, expires_at, \
             closed_at",
        )
        .bind(offer.team_id.0)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO team_ownership_offers \
             (id, team_id, from_user_id, to_user_id, status, offered_at, expires_at, closed_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(offer.id)
        .bind(offer.team_id.0)
        .bind(&offer.from_user_id)
        .bind(&offer.to_user_id)
        .bind(offer.status.as_str())
        .bind(offer.offered_at)
        .bind(offer.expires_at)
        .bind(offer.closed_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let replaced = replaced
            .iter()
            .map(row_to_offer)
            .collect::<Result<_, _>>()?;
        tx.commit().await.map_err(db)?;
        Ok(Some(replaced))
    }

    async fn latest(&self, team_id: &TeamId) -> Result<Option<OwnershipOffer>, RepositoryError> {
        let row = sqlx::query(
            "SELECT id, team_id, from_user_id, to_user_id, status, offered_at, expires_at, \
             closed_at FROM team_ownership_offers WHERE team_id = $1 \
             ORDER BY (status = 'pending') DESC, offered_at DESC LIMIT 1",
        )
        .bind(team_id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_offer).transpose()
    }

    async fn close(&self, id: Uuid, outcome: OfferStatus) -> Result<bool, RepositoryError> {
        let closed = sqlx::query(
            "UPDATE team_ownership_offers SET status = $2, closed_at = now() \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .bind(outcome.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(closed.rows_affected() > 0)
    }

    async fn accept(&self, offer: &OwnershipOffer) -> Result<bool, RepositoryError> {
        // A transaction that is dropped before its commit stores nothing.
        let mut tx = self.pool.begin().await.map_err(db)?;
        lock_members(&mut tx, &offer.team_id).await.map_err(db)?;
        if !as_offered(&mut tx, offer).await? {
            return Ok(false);
        }
        let accepted = sqlx::query(
            "UPDATE team_ownership_offers SET status = 'accepted', closed_at = now() \
             WHERE id = $1 AND status = 'pending' AND expires_at > now()",
        )
        .bind(offer.id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if accepted.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("UPDATE teams SET owner_user_id = $2 WHERE id = $1")
            .bind(offer.team_id.0)
            .bind(&offer.to_user_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "UPDATE team_memberships \
             SET role = CASE WHEN user_id = $2 THEN 'owner' ELSE 'admin' END \
             WHERE team_id = $1 AND user_id IN ($2, $3)",
        )
        .bind(offer.team_id.0)
        .bind(&offer.to_user_id)
        .bind(&offer.from_user_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        owe_handover(&mut tx, &offer.team_id, &offer.from_user_id)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn lapse(&self, now: DateTime<Utc>) -> Result<Vec<OwnershipOffer>, RepositoryError> {
        let rows = sqlx::query(
            "UPDATE team_ownership_offers SET status = 'lapsed', closed_at = expires_at \
             WHERE status = 'pending' AND expires_at <= $1 \
             RETURNING id, team_id, from_user_id, to_user_id, status, offered_at, expires_at, \
             closed_at",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(row_to_offer).collect()
    }
}
