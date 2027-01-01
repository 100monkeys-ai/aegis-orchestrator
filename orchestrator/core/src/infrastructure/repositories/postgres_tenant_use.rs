// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # What a tenant uses, in PostgreSQL (AEGIS ADR-073 §6, clause 8)
//!
//! The operators' view of the tenants. Every read for a page of tenants
//! takes the whole page at once, so a list of 200 tenants asks as often as
//! one tenant does.
//!
//! - The numbers are those a refusal goes by: what `count_running`,
//!   `count_active` and `sum_allocated_size_by_owner` count, and the tier
//!   `application::tenant_quota::quota_tier` answers. `tenant_use_postgres`
//!   holds each pair equal.
//! - A run is answered by its name, state and times, never by its input or
//!   output, and a user by their id, never by their address.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::postgres::PgPool;
use uuid::Uuid;

use super::{postgres_billing, postgres_team, postgres_team_plan_grant};
use crate::domain::billing::SubscriptionStatus;
use crate::domain::rate_limit::RateLimitBucket;
use crate::domain::repository::RepositoryError;
use crate::domain::team::TeamStatus;
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::domain::volume::{VolumeBackend, VolumeId};
use crate::infrastructure::rate_limit::PostgresWindowEnforcer;

/// A number a tenant's plan holds it to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantUsePart {
    /// Agent runs that are pending or running.
    Executions,
    /// Agents that are active.
    Agents,
    /// The bytes set aside for its people's volumes, full or empty.
    Storage,
}

/// The volumes that count against a person's storage
/// (`Volume::counts_against_quota`), as `sum_allocated_size_by_owner` reads
/// them for one person.
macro_rules! counted_volumes {
    ($select:literal, $tenants:literal, $rest:literal) => {
        concat!(
            "SELECT ",
            $select,
            " FROM volumes WHERE tenant_id = ",
            $tenants,
            " AND owner_user_id IS NOT NULL \
             AND storage_class ->> 'type' IS DISTINCT FROM 'ephemeral' \
             AND status #>> '{}' NOT IN ('deleted', 'deleting') ",
            $rest
        )
    };
}

impl TenantUsePart {
    fn sql(self) -> &'static str {
        match self {
            Self::Executions => {
                "SELECT tenant_id, COUNT(*) FROM executions \
                 WHERE tenant_id = ANY($1) AND status IN ('running', 'pending') \
                 GROUP BY tenant_id"
            }
            Self::Agents => {
                "SELECT tenant_id, COUNT(*) FROM agents \
                 WHERE tenant_id = ANY($1) AND status = 'active' GROUP BY tenant_id"
            }
            Self::Storage => counted_volumes!(
                "tenant_id, SUM(size_limit_bytes)::BIGINT",
                "ANY($1)",
                "GROUP BY tenant_id"
            ),
        }
    }
}

/// The platform's model calls and tokens of a tenant, as the rate limits
/// count them in the 30-day windows that are open now. Each person's window
/// opens with their first call, so `since` is the oldest one's opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUse {
    pub tokens: u64,
    pub calls: u64,
    /// `None` when no window is open: nothing was used.
    pub since: Option<DateTime<Utc>>,
}

/// A volume that counts against its person's storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountedVolume {
    pub id: VolumeId,
    /// Whether its storage can say how much it holds. The others answer 0
    /// whatever they hold.
    pub measurable: bool,
}

/// Someone who may act in a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TenantUser {
    pub user_id: String,
    /// Their role in a team; `None` where the tenant knows no roles.
    pub role: Option<String>,
    pub since: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TenantAgent {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TenantRun {
    pub id: Uuid,
    /// `agent` or `workflow`.
    pub kind: String,
    /// The agent's or the workflow's name.
    pub name: String,
    pub status: String,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// A team, as far as tiers go.
struct TeamRow {
    id: Uuid,
    tenant_id: String,
    owner_user_id: String,
    tier: TenantTier,
    status: TeamStatus,
}

/// What the tiers of a page of tenants are made of.
struct TierFacts {
    /// The teams of the page and those its people are active members of.
    teams: Vec<TeamRow>,
    /// The teams each person of the page is an active member of.
    teams_of: HashMap<String, Vec<Uuid>>,
    /// The tier of each subscription that is paid or on trial, by tenant.
    paid: HashMap<String, TenantTier>,
    /// The plans operators gave that hold today, by tenant.
    given: HashMap<String, TenantTier>,
}

impl TierFacts {
    fn paid_by(&self, tenant_id: &str) -> Option<TenantTier> {
        self.paid.get(tenant_id).copied()
    }

    /// What the team's owner pays for it by their own subscription.
    fn paid_by_owner(&self, team: &TeamRow) -> Option<TenantTier> {
        let owners = TenantId::for_consumer_user(&team.owner_user_id).ok()?;
        self.paid_by(owners.as_str())
            .filter(TenantTier::allows_colony)
    }

    /// `application::person_tier::effective_tier`.
    fn of_person(&self, own: TenantTier, person: &str) -> TenantTier {
        let joined = self
            .teams_of
            .get(person)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let tier = self
            .teams
            .iter()
            .filter(|team| team.status == TeamStatus::Active && joined.contains(&team.id))
            .map(|team| {
                let teams_own = self
                    .paid_by(&team.tenant_id)
                    .filter(TenantTier::allows_colony);
                let paid = self.paid_by_owner(team).max(teams_own).unwrap_or(team.tier);
                let given = self.given.get(&team.tenant_id).copied();
                given.map_or(paid, |given| given.max(paid))
            })
            .fold(own, TenantTier::max);
        // A person's limits know no tier above Enterprise.
        tier.min(TenantTier::Enterprise)
    }

    /// `application::tenant_quota::quota_tier`.
    fn held_to(&self, tenant: &TenantId) -> TenantTier {
        if tenant.is_system() || tenant.is_consumer() {
            return TenantTier::System;
        }
        let own = self.paid_by(tenant.as_str()).unwrap_or(TenantTier::Free);
        if let Some(person) = tenant.consumer_user_sub() {
            return self.of_person(own, &person);
        }
        if !tenant.is_team() {
            return own;
        }
        let owners = self
            .teams
            .iter()
            .find(|team| team.tenant_id == tenant.as_str())
            .filter(|team| team.status == TeamStatus::Active)
            .and_then(|team| self.paid_by_owner(team));
        let given = self.given.get(tenant.as_str()).copied();
        owners.into_iter().chain(given).fold(own, TenantTier::max)
    }
}

/// Reads what tenants use and hold.
pub struct PostgresTenantUse {
    pool: PgPool,
}

impl PostgresTenantUse {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The tier each of `tenants` is held to now, in four reads however many
    /// they are.
    pub async fn tiers(
        &self,
        tenants: &[TenantId],
    ) -> Result<HashMap<TenantId, TenantTier>, RepositoryError> {
        let people: Vec<String> = tenants
            .iter()
            .filter_map(TenantId::consumer_user_sub)
            .collect();
        let memberships: Vec<(String, Uuid)> = sqlx::query_as(
            "SELECT user_id, team_id FROM team_memberships \
             WHERE user_id = ANY($1) AND status = 'active'",
        )
        .bind(&people)
        .fetch_all(&self.pool)
        .await?;
        let joined: Vec<Uuid> = memberships.iter().map(|(_, team)| *team).collect();
        let mut teams_of: HashMap<String, Vec<Uuid>> = HashMap::new();
        for (person, team) in memberships {
            teams_of.entry(person).or_default().push(team);
        }

        let mut payers = names_of(tenants);
        let rows: Vec<(Uuid, String, String, String, String)> = sqlx::query_as(
            "SELECT id, tenant_id, owner_user_id, tier, status FROM teams \
             WHERE tenant_id = ANY($1) OR id = ANY($2)",
        )
        .bind(&payers)
        .bind(&joined)
        .fetch_all(&self.pool)
        .await?;
        let mut teams = Vec::with_capacity(rows.len());
        for (id, tenant_id, owner_user_id, tier, status) in rows {
            if let Ok(owners) = TenantId::for_consumer_user(&owner_user_id) {
                payers.push(owners.as_str().to_string());
            }
            payers.push(tenant_id.clone());
            teams.push(TeamRow {
                id,
                tenant_id,
                owner_user_id,
                tier: postgres_team::parse_tier(&tier)?,
                status: status
                    .parse::<TeamStatus>()
                    .map_err(RepositoryError::Serialization)?,
            });
        }

        let subscriptions: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT tenant_id, tier, status FROM tenant_subscriptions WHERE tenant_id = ANY($1)",
        )
        .bind(&payers)
        .fetch_all(&self.pool)
        .await?;
        let paid = subscriptions
            .into_iter()
            .filter(|(_, _, status)| {
                SubscriptionStatus::from_stripe(status).is_active_or_trialing()
            })
            .map(|(tenant, tier, _)| (tenant, postgres_billing::parse_tier(&tier)))
            .collect();
        let given = postgres_team_plan_grant::plans_held(&self.pool, &payers)
            .await?
            .into_iter()
            .map(|plan| (plan.tenant_id.as_str().to_string(), plan.tier))
            .collect();

        let facts = TierFacts {
            teams,
            teams_of,
            paid,
            given,
        };
        Ok(tenants
            .iter()
            .map(|tenant| (tenant.clone(), facts.held_to(tenant)))
            .collect())
    }

    /// How much of `part` each of `tenants` uses, in one read. A tenant that
    /// uses none is answered 0.
    pub async fn counted(
        &self,
        part: TenantUsePart,
        tenants: &[TenantId],
    ) -> Result<HashMap<TenantId, u64>, RepositoryError> {
        let rows: Vec<(String, i64)> = sqlx::query_as(part.sql())
            .bind(names_of(tenants))
            .fetch_all(&self.pool)
            .await?;
        let used: HashMap<String, i64> = rows.into_iter().collect();
        Ok(tenants
            .iter()
            .map(|tenant| {
                let count = used.get(tenant.as_str()).copied().unwrap_or(0);
                (tenant.clone(), count.max(0) as u64)
            })
            .collect())
    }

    /// What the rate limits count of the tenant's model use: its own windows
    /// and those of each person in it ([`PostgresWindowEnforcer::scope_parts`]).
    pub async fn model_use(&self, tenant: &TenantId) -> Result<ModelUse, RepositoryError> {
        let open = PostgresWindowEnforcer::open_window_bound(Utc::now(), &RateLimitBucket::Monthly);
        let rows: Vec<(String, i64, DateTime<Utc>)> = sqlx::query_as(
            "SELECT resource_type, SUM(counter)::BIGINT, MIN(window_start) \
             FROM rate_limit_counters \
             WHERE bucket = 'monthly' AND window_start >= $2 \
               AND resource_type IN ('llm_call', 'llm_token') \
               AND ((scope_type = 'tenant' AND scope_id = $1::text) \
                 OR (scope_type = 'user' AND starts_with(scope_id, $1::text || ':'))) \
             GROUP BY resource_type",
        )
        .bind(tenant.as_str())
        .bind(open)
        .fetch_all(&self.pool)
        .await?;
        let sum = |resource: &str| {
            rows.iter()
                .find(|(name, _, _)| name == resource)
                .map_or(0, |(_, total, _)| (*total).max(0) as u64)
        };
        Ok(ModelUse {
            tokens: sum("llm_token"),
            calls: sum("llm_call"),
            since: rows.iter().map(|(_, _, opened)| *opened).min(),
        })
    }

    /// The volumes whose sizes [`TenantUsePart::Storage`] sums.
    pub async fn volumes(&self, tenant: &TenantId) -> Result<Vec<CountedVolume>, RepositoryError> {
        let rows: Vec<(Uuid, serde_json::Value)> =
            sqlx::query_as(counted_volumes!("id, backend", "$1", "ORDER BY id"))
                .bind(tenant.as_str())
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, backend)| CountedVolume {
                id: VolumeId(id),
                measurable: matches!(
                    serde_json::from_value(backend),
                    Ok(VolumeBackend::SeaweedFS { remote_path, .. }) if !remote_path.is_empty()
                ),
            })
            .collect())
    }

    /// The active members of the team whose tenant this is, longest first.
    pub async fn team_members(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TenantUser>, RepositoryError> {
        let rows: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT m.user_id, m.role, m.joined_at \
             FROM team_memberships m JOIN teams t ON t.id = m.team_id \
             WHERE t.tenant_id = $1 AND m.status = 'active' \
             ORDER BY m.joined_at, m.user_id LIMIT $2 OFFSET $3",
        )
        .bind(tenant.as_str())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(user_id, role, joined)| TenantUser {
                user_id,
                role: Some(role),
                since: Some(joined),
            })
            .collect())
    }

    /// The tenant's own agents, the active ones first, by name.
    pub async fn agents(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TenantAgent>, RepositoryError> {
        type Row = (Uuid, String, String, DateTime<Utc>, DateTime<Utc>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, name, status, created_at, updated_at FROM agents \
             WHERE tenant_id = $1 \
             ORDER BY status <> 'active', name, id LIMIT $2 OFFSET $3",
        )
        .bind(tenant.as_str())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name, status, created_at, updated_at)| TenantAgent {
                id,
                name,
                status,
                created_at,
                updated_at,
            })
            .collect())
    }

    /// The tenant's runs of agents and of workflows together, newest first.
    pub async fn runs(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TenantRun>, RepositoryError> {
        type Row = (
            Uuid,
            String,
            String,
            String,
            DateTime<Utc>,
            Option<DateTime<Utc>>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, kind, name, status, started_at, completed_at FROM ( \
               (SELECT e.id, 'agent'::text AS kind, a.name, e.status, e.started_at, \
                       e.completed_at \
                FROM executions e JOIN agents a ON a.id = e.agent_id \
                WHERE e.tenant_id = $1 ORDER BY e.started_at DESC, e.id LIMIT $2::bigint + $3::bigint) \
               UNION ALL \
               (SELECT w.id, 'workflow'::text, f.name, w.status, w.started_at, \
                       w.completed_at \
                FROM workflow_executions w JOIN workflows f ON f.id = w.workflow_id \
                WHERE w.tenant_id = $1 ORDER BY w.started_at DESC, w.id LIMIT $2::bigint + $3::bigint) \
             ) AS runs ORDER BY started_at DESC, id LIMIT $2 OFFSET $3",
        )
        .bind(tenant.as_str())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, kind, name, status, started_at, completed_at)| TenantRun {
                    id,
                    kind,
                    name,
                    status,
                    started_at,
                    completed_at,
                },
            )
            .collect())
    }
}

fn names_of(tenants: &[TenantId]) -> Vec<String> {
    tenants.iter().map(|t| t.as_str().to_string()).collect()
}
