// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Given plans in PostgreSQL (AEGIS ADR-111, Update
//! `plan-by-hand-2026-12-23`)
//!
//! The table is `team_plan_grants` (migration 190). Giving or ending a plan
//! locks the team's plans, writes the change and appends its
//! `admin_audit_log` row with the whole record before and after, in one
//! transaction: neither is written without the other. It writes nothing to
//! `tenant_subscriptions`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::team_plan_grant::{
    given_tier, team_plan_target, GivenPlan, PlanEnd, PlanGiven, PlanOperator, PlanToGive,
    TeamPlanGrantRepository, TEAM_PLAN_ENDED_ACTION, TEAM_PLAN_GIVEN_ACTION,
    TEAM_PLAN_REPLACED_ACTION,
};

const COLUMNS: &str = "id, tenant_id, tier, until_date, reason, given_by, given_by_name, \
     given_at, ended_at, ended_by, ended_by_name, end_reason";

/// The `end_reason` of a plan another one replaced.
const REPLACED: &str = "replaced by another given plan";

fn corrupt(what: &str) -> RepositoryError {
    RepositoryError::Serialization(format!("a stored given plan's {what} is malformed"))
}

fn from_row(row: &PgRow) -> Result<GivenPlan, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let tier: String = row.try_get("tier")?;
    let ended_at: Option<DateTime<Utc>> = row.try_get("ended_at")?;
    let ended = match ended_at {
        Some(at) => Some(PlanEnd {
            at,
            by: PlanOperator {
                sub: row.try_get("ended_by")?,
                name: row.try_get("ended_by_name")?,
            },
            reason: row.try_get("end_reason")?,
        }),
        None => None,
    };
    Ok(GivenPlan {
        id: row.try_get("id")?,
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("tenant"))?,
        tier: given_tier(&tier).ok_or_else(|| corrupt("tier"))?,
        until: row.try_get("until_date")?,
        reason: row.try_get("reason")?,
        given_by: PlanOperator {
            sub: row.try_get("given_by")?,
            name: row.try_get("given_by_name")?,
        },
        given_at: row.try_get("given_at")?,
        ended,
    })
}

/// The given plan `tenant` holds now, for the tier it is held to.
pub(super) async fn plan_held(
    pool: &PgPool,
    tenant: &TenantId,
) -> Result<Option<GivenPlan>, RepositoryError> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM team_plan_grants \
         WHERE tenant_id = $1 AND ended_at IS NULL AND until_date >= $2"
    ))
    .bind(tenant.as_str())
    .bind(Utc::now().date_naive())
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(from_row)
    .transpose()
}

/// [`plan_held`] for each of `tenants` that holds one, in one read.
pub(super) async fn plans_held(
    pool: &PgPool,
    tenants: &[String],
) -> Result<Vec<GivenPlan>, RepositoryError> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM team_plan_grants \
         WHERE tenant_id = ANY($1) AND ended_at IS NULL AND until_date >= $2"
    ))
    .bind(tenants)
    .bind(Utc::now().date_naive())
    .fetch_all(pool)
    .await?
    .iter()
    .map(from_row)
    .collect()
}

/// The plan of `tenant` that is not closed, whether or not its day has
/// passed. One act on a team's plans at a time: the next one waits here.
async fn open_plan(
    tx: &mut Transaction<'_, Postgres>,
    tenant: &TenantId,
) -> Result<Option<GivenPlan>, RepositoryError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 190))")
        .bind(tenant.as_str())
        .execute(&mut **tx)
        .await?;
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM team_plan_grants WHERE tenant_id = $1 AND ended_at IS NULL"
    ))
    .bind(tenant.as_str())
    .fetch_optional(&mut **tx)
    .await?
    .as_ref()
    .map(from_row)
    .transpose()
}

async fn close(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    reason: &str,
    operator: &PlanOperator,
) -> Result<GivenPlan, RepositoryError> {
    let row = sqlx::query(&format!(
        "UPDATE team_plan_grants SET ended_at = now(), ended_by = $2, ended_by_name = $3, \
         end_reason = $4 WHERE id = $1 RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(&operator.sub)
    .bind(&operator.name)
    .bind(reason)
    .fetch_one(&mut **tx)
    .await?;
    from_row(&row)
}

async fn append_audit(
    tx: &mut Transaction<'_, Postgres>,
    operator: &PlanOperator,
    action: &str,
    tenant: &TenantId,
    before: Option<Value>,
    after: Value,
) -> Result<(), RepositoryError> {
    sqlx::query(
        "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
         after_state) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&operator.sub)
    .bind(action)
    .bind(team_plan_target(tenant))
    .bind(before)
    .bind(after)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub struct PostgresTeamPlanGrantRepository {
    pool: PgPool,
}

impl PostgresTeamPlanGrantRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl TeamPlanGrantRepository for PostgresTeamPlanGrantRepository {
    async fn history(&self, tenant: &TenantId) -> Result<Vec<GivenPlan>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM team_plan_grants WHERE tenant_id = $1 ORDER BY given_at DESC"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(from_row)
        .collect()
    }

    async fn holding(&self) -> Result<Vec<GivenPlan>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM team_plan_grants \
             WHERE ended_at IS NULL AND until_date >= $1 ORDER BY until_date, tenant_id"
        ))
        .bind(Utc::now().date_naive())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(from_row)
        .collect()
    }

    async fn give(
        &self,
        tenant: &TenantId,
        plan: &PlanToGive,
        operator: &PlanOperator,
    ) -> Result<PlanGiven, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let open = open_plan(&mut tx, tenant).await?;
        if let Some(open) = &open {
            close(&mut tx, open.id, REPLACED, operator).await?;
        }
        let row = sqlx::query(&format!(
            "INSERT INTO team_plan_grants \
             (id, tenant_id, tier, until_date, reason, given_by, given_by_name) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {COLUMNS}"
        ))
        .bind(Uuid::new_v4())
        .bind(tenant.as_str())
        .bind(plan.tier.as_keycloak_str())
        .bind(plan.until)
        .bind(&plan.reason)
        .bind(&operator.sub)
        .bind(&operator.name)
        .fetch_one(&mut *tx)
        .await?;
        let given = from_row(&row)?;
        // A plan whose day has passed held nothing any more: this one
        // replaces it on record only.
        let replaced = open.filter(|open| open.holds_on(Utc::now().date_naive()));
        let action = match replaced {
            Some(_) => TEAM_PLAN_REPLACED_ACTION,
            None => TEAM_PLAN_GIVEN_ACTION,
        };
        let before = replaced.as_ref().map(GivenPlan::record);
        append_audit(&mut tx, operator, action, tenant, before, given.record()).await?;
        tx.commit().await?;
        Ok(PlanGiven {
            plan: given,
            replaced,
        })
    }

    async fn end(
        &self,
        tenant: &TenantId,
        reason: &str,
        operator: &PlanOperator,
    ) -> Result<Option<GivenPlan>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let held = open_plan(&mut tx, tenant)
            .await?
            .filter(|open| open.holds_on(Utc::now().date_naive()));
        let Some(held) = held else {
            return Ok(None);
        };
        let ended = close(&mut tx, held.id, reason, operator).await?;
        append_audit(
            &mut tx,
            operator,
            TEAM_PLAN_ENDED_ACTION,
            tenant,
            Some(held.record()),
            ended.record(),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(ended))
    }
}
