// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Billing Repository
//!
//! Persistence for `TenantSubscription` — the Stripe ↔ tenant billing link.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;

use crate::domain::billing::{SubscriptionStatus, SubscriptionTerms, TenantSubscription};
use crate::domain::repository::RepositoryError;
use crate::domain::team_plan_grant::GivenPlan;
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;

/// Repository trait for tenant subscription persistence.
#[async_trait]
pub trait BillingRepository: Send + Sync {
    /// Upsert a subscription record (insert or update on conflict).
    async fn upsert_subscription(&self, sub: &TenantSubscription) -> Result<(), RepositoryError>;

    /// Look up subscription by tenant ID.
    async fn get_subscription(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<TenantSubscription>, RepositoryError>;

    /// Look up subscription by Stripe customer ID.
    async fn get_subscription_by_customer(
        &self,
        stripe_customer_id: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError>;

    /// Look up subscription by Stripe subscription ID. Used by webhook
    /// self-healing when the `stripe_customer_id` lookup misses (e.g.
    /// the cached customer id drifted).
    async fn get_subscription_by_stripe_sub_id(
        &self,
        stripe_subscription_id: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError>;

    /// Look up subscription by immutable Keycloak `user_sub`. This is the
    /// authoritative identity axis for consumer (per-user) subscriptions
    /// and is resilient to `tenant_id` drift.
    async fn get_subscription_by_user_sub(
        &self,
        user_sub: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError>;

    /// Rebind a consumer subscription row to a new `tenant_id`, keyed on
    /// the immutable `user_sub`. Used when the cached `tenant_id` on a
    /// subscription row drifts away from the JWT-resolved tenant for the
    /// same Keycloak user.
    async fn update_tenant_id_for_user_sub(
        &self,
        user_sub: &str,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError>;

    /// Clear the `stripe_subscription_id` column for a tenant. Used when
    /// the cached subscription no longer exists in Stripe and we want to
    /// prevent further operations on a dead reference.
    async fn clear_stripe_subscription_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<(), RepositoryError>;

    /// Update tier, status, and period end for an existing subscription.
    async fn update_tier(
        &self,
        tenant_id: &TenantId,
        tier: &TenantTier,
        status: &SubscriptionStatus,
        period_end: Option<DateTime<Utc>>,
    ) -> Result<(), RepositoryError>;

    /// Every row there is, for the operators' comparison with Stripe. Empty
    /// from a store that is not asked for it (a test's table).
    async fn all_subscriptions(&self) -> Result<Vec<TenantSubscription>, RepositoryError> {
        Ok(Vec::new())
    }

    /// How the subscription is paid and when it ends, as last kept. `None`
    /// from a store that keeps no terms (a test's table).
    async fn subscription_terms(
        &self,
        _tenant_id: &TenantId,
    ) -> Result<Option<SubscriptionTerms>, RepositoryError> {
        Ok(None)
    }

    /// Keep what Stripe said last of `subscription_id`, unless the tenant's
    /// row is another subscription's by now. A date or an interval it left out
    /// does not erase the one kept.
    async fn keep_subscription_terms(
        &self,
        _tenant_id: &TenantId,
        _subscription_id: &str,
        _terms: &SubscriptionTerms,
    ) -> Result<(), RepositoryError> {
        Ok(())
    }

    /// Update the `seat_count` column of a tenant's subscription. Used by the
    /// Stripe webhook reconciliation path (ADR-111 §Billing Model).
    /// `NotFound` when the tenant has none.
    async fn update_seat_count(
        &self,
        tenant_id: &TenantId,
        seat_count: u32,
    ) -> Result<(), RepositoryError>;

    /// The plan an operator gave `team` by hand, while it holds
    /// (ADR-111, Update `plan-by-hand-2026-12-23`). It is read here, beside
    /// what is paid for, so that whoever reads one can read the other; no
    /// method of this trait writes it. `None` from a store that keeps no
    /// given plans (a test's table).
    async fn given_plan(&self, _team: &TenantId) -> Result<Option<GivenPlan>, RepositoryError> {
        Ok(None)
    }
}

pub struct PostgresBillingRepository {
    pool: PgPool,
}

impl PostgresBillingRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

pub(super) fn parse_tier(s: &str) -> TenantTier {
    match s {
        "free" => TenantTier::Free,
        "pro" => TenantTier::Pro,
        "business" => TenantTier::Business,
        "enterprise" => TenantTier::Enterprise,
        "system" => TenantTier::System,
        _ => TenantTier::Free,
    }
}

fn tier_to_str(tier: &TenantTier) -> &'static str {
    match tier {
        TenantTier::Free => "free",
        TenantTier::Pro => "pro",
        TenantTier::Business => "business",
        TenantTier::Enterprise => "enterprise",
        TenantTier::System => "system",
    }
}

fn row_to_subscription(row: &sqlx::postgres::PgRow) -> Result<TenantSubscription, RepositoryError> {
    let tenant_id_str: String = row.get("tenant_id");
    let tenant_id = TenantId::from_string(&tenant_id_str)
        .map_err(|e| RepositoryError::Serialization(format!("Invalid tenant id: {e}")))?;

    Ok(TenantSubscription {
        tenant_id,
        stripe_customer_id: row.get("stripe_customer_id"),
        stripe_subscription_id: row.get("stripe_subscription_id"),
        tier: parse_tier(row.get::<String, _>("tier").as_str()),
        status: SubscriptionStatus::from_stripe(row.get::<String, _>("status").as_str()),
        current_period_end: row.get("current_period_end"),
        cancel_at_period_end: row.get("cancel_at_period_end"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        seat_count: row.get::<i32, _>("seat_count") as u32,
        user_sub: row.get("user_sub"),
    })
}

#[async_trait]
impl BillingRepository for PostgresBillingRepository {
    async fn given_plan(&self, team: &TenantId) -> Result<Option<GivenPlan>, RepositoryError> {
        super::postgres_team_plan_grant::plan_held(&self.pool, team).await
    }

    async fn upsert_subscription(&self, sub: &TenantSubscription) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            INSERT INTO tenant_subscriptions (
                tenant_id, stripe_customer_id, stripe_subscription_id,
                tier, status, current_period_end, cancel_at_period_end,
                created_at, updated_at, seat_count, user_sub
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (tenant_id) DO UPDATE SET
                stripe_customer_id = EXCLUDED.stripe_customer_id,
                stripe_subscription_id = EXCLUDED.stripe_subscription_id,
                tier = EXCLUDED.tier,
                status = EXCLUDED.status,
                current_period_end = EXCLUDED.current_period_end,
                cancel_at_period_end = EXCLUDED.cancel_at_period_end,
                billing_interval = CASE
                    WHEN tenant_subscriptions.stripe_subscription_id
                        IS NOT DISTINCT FROM EXCLUDED.stripe_subscription_id
                    THEN tenant_subscriptions.billing_interval END,
                ends_at = CASE
                    WHEN tenant_subscriptions.stripe_subscription_id
                        IS NOT DISTINCT FROM EXCLUDED.stripe_subscription_id
                    THEN tenant_subscriptions.ends_at END,
                updated_at = EXCLUDED.updated_at,
                seat_count = EXCLUDED.seat_count,
                user_sub = EXCLUDED.user_sub
            "#,
        )
        .bind(sub.tenant_id.as_str())
        .bind(&sub.stripe_customer_id)
        .bind(&sub.stripe_subscription_id)
        .bind(tier_to_str(&sub.tier))
        .bind(sub.status.as_str())
        .bind(sub.current_period_end)
        .bind(sub.cancel_at_period_end)
        .bind(sub.created_at)
        .bind(sub.updated_at)
        .bind(sub.seat_count as i32)
        .bind(&sub.user_sub)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to upsert subscription: {e}")))?;

        Ok(())
    }

    async fn get_subscription(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id, stripe_customer_id, stripe_subscription_id,
                   tier, status, current_period_end, cancel_at_period_end,
                   created_at, updated_at, seat_count, user_sub
            FROM tenant_subscriptions
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        match row {
            Some(ref r) => Ok(Some(row_to_subscription(r)?)),
            None => Ok(None),
        }
    }

    async fn get_subscription_by_customer(
        &self,
        stripe_customer_id: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id, stripe_customer_id, stripe_subscription_id,
                   tier, status, current_period_end, cancel_at_period_end,
                   created_at, updated_at, seat_count, user_sub
            FROM tenant_subscriptions
            WHERE stripe_customer_id = $1
            "#,
        )
        .bind(stripe_customer_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        match row {
            Some(ref r) => Ok(Some(row_to_subscription(r)?)),
            None => Ok(None),
        }
    }

    async fn get_subscription_by_stripe_sub_id(
        &self,
        stripe_subscription_id: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id, stripe_customer_id, stripe_subscription_id,
                   tier, status, current_period_end, cancel_at_period_end,
                   created_at, updated_at, seat_count, user_sub
            FROM tenant_subscriptions
            WHERE stripe_subscription_id = $1
            "#,
        )
        .bind(stripe_subscription_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        match row {
            Some(ref r) => Ok(Some(row_to_subscription(r)?)),
            None => Ok(None),
        }
    }

    async fn clear_stripe_subscription_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            UPDATE tenant_subscriptions
            SET stripe_subscription_id = NULL, updated_at = NOW()
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id.as_str())
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to clear stripe_subscription_id: {e}"))
        })?;
        Ok(())
    }

    async fn get_subscription_by_user_sub(
        &self,
        user_sub: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id, stripe_customer_id, stripe_subscription_id,
                   tier, status, current_period_end, cancel_at_period_end,
                   created_at, updated_at, seat_count, user_sub
            FROM tenant_subscriptions
            WHERE user_sub = $1
            "#,
        )
        .bind(user_sub)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        match row {
            Some(ref r) => Ok(Some(row_to_subscription(r)?)),
            None => Ok(None),
        }
    }

    async fn update_tenant_id_for_user_sub(
        &self,
        user_sub: &str,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            UPDATE tenant_subscriptions
            SET tenant_id = $2, updated_at = NOW()
            WHERE user_sub = $1
            "#,
        )
        .bind(user_sub)
        .bind(new_tenant_id.as_str())
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to rebind tenant_id for user_sub: {e}"))
        })?;
        Ok(())
    }

    async fn update_tier(
        &self,
        tenant_id: &TenantId,
        tier: &TenantTier,
        status: &SubscriptionStatus,
        period_end: Option<DateTime<Utc>>,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            UPDATE tenant_subscriptions
            SET tier = $2, status = $3, current_period_end = $4, updated_at = NOW()
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(tier_to_str(tier))
        .bind(status.as_str())
        .bind(period_end)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to update subscription tier: {e}"))
        })?;

        Ok(())
    }

    async fn all_subscriptions(&self) -> Result<Vec<TenantSubscription>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT tenant_id, stripe_customer_id, stripe_subscription_id,
                   tier, status, current_period_end, cancel_at_period_end,
                   created_at, updated_at, seat_count, user_sub
            FROM tenant_subscriptions
            ORDER BY tenant_id
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to list subscriptions: {e}")))?;
        rows.iter().map(row_to_subscription).collect()
    }

    async fn subscription_terms(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<SubscriptionTerms>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT billing_interval, current_period_end, cancel_at_period_end, ends_at
            FROM tenant_subscriptions
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to read subscription terms: {e}"))
        })?;
        Ok(row.map(|row| SubscriptionTerms {
            billing_interval: row.get("billing_interval"),
            current_period_end: row.get("current_period_end"),
            cancelled: row.get("cancel_at_period_end"),
            ends_at: row.get("ends_at"),
        }))
    }

    async fn keep_subscription_terms(
        &self,
        tenant_id: &TenantId,
        subscription_id: &str,
        terms: &SubscriptionTerms,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            UPDATE tenant_subscriptions
            SET billing_interval = COALESCE($3, billing_interval),
                current_period_end = COALESCE($4, current_period_end),
                cancel_at_period_end = $5,
                ends_at = $6,
                updated_at = NOW()
            WHERE tenant_id = $1
              AND (stripe_subscription_id = $2 OR stripe_subscription_id IS NULL)
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(subscription_id)
        .bind(&terms.billing_interval)
        .bind(terms.current_period_end)
        .bind(terms.cancelled)
        .bind(terms.ends_at)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to keep subscription terms: {e}"))
        })?;
        Ok(())
    }

    async fn update_seat_count(
        &self,
        tenant_id: &TenantId,
        seat_count: u32,
    ) -> Result<(), RepositoryError> {
        let updated = sqlx::query(
            r#"
            UPDATE tenant_subscriptions
            SET seat_count = $2, updated_at = NOW()
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(seat_count as i32)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to update seat_count: {e}")))?;
        if updated.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "subscription of tenant {}",
                tenant_id.as_str()
            )));
        }
        Ok(())
    }
}
