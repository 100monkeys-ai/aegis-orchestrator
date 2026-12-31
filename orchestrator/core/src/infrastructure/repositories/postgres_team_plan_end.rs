// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The ends of teams' plans in PostgreSQL (AEGIS ADR-111, Update
//! `a-plan-ends-2026-12-23`)
//!
//! The table is `team_plan_ends` (migration 191). Who pays for a team is
//! read from the subscriptions and the plans operators gave.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::Row;

use super::{BillingRepository, PgTeamRepository, PostgresBillingRepository};
use crate::application::team_plan_end::{Payments, PlanEnd, PlanEndStore};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::{Team, TeamRepository};

const COLUMNS: &str = "tenant_id, ended_on, closes_on, paid_again_on";

fn from_row(row: &PgRow) -> Result<PlanEnd, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    Ok(PlanEnd {
        tenant_id: TenantId::new(tenant).map_err(|e| {
            RepositoryError::Serialization(format!("a stored plan end's tenant is malformed: {e}"))
        })?,
        ended_on: row.try_get("ended_on")?,
        closes_on: row.try_get("closes_on")?,
        paid_again_on: row.try_get("paid_again_on")?,
    })
}

pub struct PostgresPlanEndStore {
    teams: PgTeamRepository,
    billing: PostgresBillingRepository,
    pool: PgPool,
}

impl PostgresPlanEndStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            teams: PgTeamRepository::new(pool.clone()),
            billing: PostgresBillingRepository::new(pool.clone()),
            pool,
        }
    }
}

#[async_trait]
impl PlanEndStore for PostgresPlanEndStore {
    async fn teams(&self) -> Result<Vec<Team>, RepositoryError> {
        let tenants: Vec<String> = sqlx::query_scalar(
            "SELECT t.tenant_id FROM teams t JOIN tenants n ON n.slug = t.tenant_id \
             WHERE n.deleted_at IS NULL ORDER BY t.tenant_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut teams = Vec::with_capacity(tenants.len());
        for tenant in tenants {
            let tenant = TenantId::new(tenant).map_err(|e| {
                RepositoryError::Serialization(format!("a team's tenant is malformed: {e}"))
            })?;
            teams.extend(self.teams.find_by_tenant_id(&tenant).await?);
        }
        Ok(teams)
    }

    async fn save_team(&self, team: &Team) -> Result<(), RepositoryError> {
        self.teams.save(team).await
    }

    async fn payments(&self, team: &Team) -> Result<Payments, RepositoryError> {
        let mut payments = Payments {
            paid: self.billing.given_plan(&team.tenant_id).await?.is_some(),
            stripe_subscriptions: Vec::new(),
        };
        // An owner without a person's id has no subscription of their own.
        let owners = TenantId::for_consumer_user(&team.owner_user_id).ok();
        for tenant in owners.iter().chain([&team.tenant_id]) {
            if let Some(sub) = self.billing.get_subscription(tenant).await? {
                payments.paid |= sub.status.is_active_or_trialing() && sub.tier.allows_colony();
                payments
                    .stripe_subscriptions
                    .extend(sub.stripe_subscription_id);
            }
        }
        Ok(payments)
    }

    async fn end_of(&self, tenant: &TenantId) -> Result<Option<PlanEnd>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM team_plan_ends WHERE tenant_id = $1"
        ))
        .bind(tenant.as_str())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(from_row)
        .transpose()
    }

    async fn open_ends(&self) -> Result<Vec<PlanEnd>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM team_plan_ends WHERE paid_again_on IS NULL \
             ORDER BY closes_on, tenant_id"
        ))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(from_row)
        .collect()
    }

    async fn save_end(&self, end: &PlanEnd) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO team_plan_ends (tenant_id, ended_on, closes_on, paid_again_on) \
             VALUES ($1, $2, $3, $4) ON CONFLICT (tenant_id) DO UPDATE SET \
             ended_on = EXCLUDED.ended_on, closes_on = EXCLUDED.closes_on, \
             paid_again_on = EXCLUDED.paid_again_on",
        )
        .bind(end.tenant_id.as_str())
        .bind(end.ended_on)
        .bind(end.closes_on)
        .bind(end.paid_again_on)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
