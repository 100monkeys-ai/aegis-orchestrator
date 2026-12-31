// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A plan an operator gives a team by hand (AEGIS ADR-111, Update
//! `plan-by-hand-2026-12-23`; DEC-111 clause 9)
//!
//! A team's plan otherwise comes from a card: its owner's subscription, or
//! its own at Stripe. A team with an agreed plan is given Business or
//! Enterprise until a day at most one year ahead, with a reason. The day is
//! the last one the plan holds, in UTC. A team has one given plan at a time;
//! giving another replaces it, and it can be ended early. Every given plan
//! stays on record.
//!
//! The team is held to the highest of its given plan and what is paid for it
//! ([`crate::application::tenant_quota::quota_tier`]).

use async_trait::async_trait;
use chrono::{DateTime, Months, NaiveDate, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::tenancy::TenantTier;

/// The `admin_audit_log.action` of a team's first given plan.
pub const TEAM_PLAN_GIVEN_ACTION: &str = "team_plan.given";

/// The `admin_audit_log.action` of a given plan that replaces another.
pub const TEAM_PLAN_REPLACED_ACTION: &str = "team_plan.replaced";

/// The `admin_audit_log.action` of a given plan ended early.
pub const TEAM_PLAN_ENDED_ACTION: &str = "team_plan.ended";

/// A given plan is marked when it ends within this many days (G7).
pub const ENDS_SOON_DAYS: i64 = 30;

/// The longest reason an act takes, in characters.
pub const MAX_REASON_CHARS: usize = 500;

/// `admin_audit_log.target_resource` of a team's given plans.
pub fn team_plan_target(tenant: &TenantId) -> String {
    format!("team-plan:{}", tenant.as_str())
}

/// Why an act on a given plan is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlanRefusal {
    #[error("the plan is business or enterprise")]
    Tier,
    #[error("the day is written YYYY-MM-DD")]
    NotADay,
    #[error("the day has passed")]
    Past,
    #[error("the day is at most one year ahead")]
    TooFar,
    #[error("a reason is required")]
    NoReason,
    #[error("the reason is at most 500 characters")]
    LongReason,
}

/// The operator who gives or ends a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanOperator {
    pub sub: String,
    pub name: Option<String>,
}

/// A plan as an operator asks to give it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanToGive {
    pub tier: TenantTier,
    pub until: NaiveDate,
    pub reason: String,
}

impl PlanToGive {
    /// The plan asked for, on the day `today` (UTC).
    pub fn parse(
        tier: &str,
        until: &str,
        reason: &str,
        today: NaiveDate,
    ) -> Result<Self, PlanRefusal> {
        let tier = given_tier(tier).ok_or(PlanRefusal::Tier)?;
        let until =
            NaiveDate::parse_from_str(until, "%Y-%m-%d").map_err(|_| PlanRefusal::NotADay)?;
        if until < today {
            return Err(PlanRefusal::Past);
        }
        if today
            .checked_add_months(Months::new(12))
            .is_none_or(|last| until > last)
        {
            return Err(PlanRefusal::TooFar);
        }
        Ok(Self {
            tier,
            until,
            reason: plan_reason(reason)?,
        })
    }
}

/// The tier a given plan may be, from its stored or requested name.
pub fn given_tier(name: &str) -> Option<TenantTier> {
    match name {
        "business" => Some(TenantTier::Business),
        "enterprise" => Some(TenantTier::Enterprise),
        _ => None,
    }
}

/// The reason of an act: never blank.
pub fn plan_reason(reason: &str) -> Result<String, PlanRefusal> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(PlanRefusal::NoReason);
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(PlanRefusal::LongReason);
    }
    Ok(reason.to_string())
}

/// How a given plan was closed: ended early, or replaced by another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEnd {
    pub at: DateTime<Utc>,
    pub by: PlanOperator,
    pub reason: String,
}

/// A given plan as it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenPlan {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub tier: TenantTier,
    /// The last day the plan holds, in UTC.
    pub until: NaiveDate,
    pub reason: String,
    pub given_by: PlanOperator,
    pub given_at: DateTime<Utc>,
    pub ended: Option<PlanEnd>,
}

impl GivenPlan {
    /// Whether the plan holds on the day `today` (UTC).
    pub fn holds_on(&self, today: NaiveDate) -> bool {
        self.ended.is_none() && today <= self.until
    }

    /// Whether the plan ends within [`ENDS_SOON_DAYS`] of `today`.
    pub fn ends_soon(&self, today: NaiveDate) -> bool {
        (self.until - today).num_days() <= ENDS_SOON_DAYS
    }

    /// What the team itself is told: never the reason, nor who gave it (G6).
    pub fn for_the_team(&self, today: NaiveDate) -> Value {
        json!({
            "tier": self.tier.as_keycloak_str(),
            "until": self.until.to_string(),
            "ends_soon": self.ends_soon(today),
        })
    }

    /// The whole record, for operators and the audit log.
    pub fn record(&self) -> Value {
        json!({
            "id": self.id,
            "tenant_id": self.tenant_id.as_str(),
            "tier": self.tier.as_keycloak_str(),
            "until": self.until.to_string(),
            "reason": self.reason,
            "given_by": self.given_by.sub,
            "given_by_name": self.given_by.name,
            "given_at": self.given_at.to_rfc3339(),
            "ended_at": self.ended.as_ref().map(|end| end.at.to_rfc3339()),
            "ended_by": self.ended.as_ref().map(|end| &end.by.sub),
            "ended_by_name": self.ended.as_ref().and_then(|end| end.by.name.as_ref()),
            "end_reason": self.ended.as_ref().map(|end| &end.reason),
        })
    }
}

/// What giving a plan changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanGiven {
    pub plan: GivenPlan,
    /// The plan that held until now, closed by this act.
    pub replaced: Option<GivenPlan>,
}

/// The given plans. Each act writes one `admin_audit_log` row in its own
/// transaction: an act whose row cannot be written does not happen (G8).
#[async_trait]
pub trait TeamPlanGrantRepository: Send + Sync {
    /// Every plan given to `tenant`, the newest first.
    async fn history(&self, tenant: &TenantId) -> Result<Vec<GivenPlan>, RepositoryError>;

    /// Every given plan that holds now, the first to end first.
    async fn holding(&self) -> Result<Vec<GivenPlan>, RepositoryError>;

    /// Give `tenant` the plan, replacing the one it has.
    async fn give(
        &self,
        tenant: &TenantId,
        plan: &PlanToGive,
        operator: &PlanOperator,
    ) -> Result<PlanGiven, RepositoryError>;

    /// End the plan `tenant` holds now. `None` when it holds none.
    async fn end(
        &self,
        tenant: &TenantId,
        reason: &str,
        operator: &PlanOperator,
    ) -> Result<Option<GivenPlan>, RepositoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn asked(tier: &str, until: &str, reason: &str) -> Result<PlanToGive, PlanRefusal> {
        PlanToGive::parse(tier, until, reason, day("2026-12-23"))
    }

    #[test]
    fn a_plan_is_business_or_enterprise_until_a_day_within_a_year_with_a_reason() {
        let given = asked("enterprise", "2027-12-23", " contract 7 ").unwrap();
        assert_eq!(given.tier, TenantTier::Enterprise);
        assert_eq!(given.reason, "contract 7");
        assert!(asked("business", "2026-12-23", "today is still a day").is_ok());

        let long = "x".repeat(MAX_REASON_CHARS + 1);
        for (tier, until, reason, refusal) in [
            ("pro", "2027-01-01", "r", PlanRefusal::Tier),
            ("system", "2027-01-01", "r", PlanRefusal::Tier),
            ("Business", "2027-01-01", "r", PlanRefusal::Tier),
            ("business", "next year", "r", PlanRefusal::NotADay),
            ("business", "2026-12-22", "r", PlanRefusal::Past),
            ("business", "2027-12-24", "r", PlanRefusal::TooFar),
            ("business", "2027-01-01", "  ", PlanRefusal::NoReason),
            ("business", "2027-01-01", &long, PlanRefusal::LongReason),
        ] {
            assert_eq!(asked(tier, until, reason), Err(refusal), "{tier} {until}");
        }
    }

    #[test]
    fn a_plan_holds_through_its_last_day_and_says_when_it_ends_soon() {
        let mut plan = GivenPlan {
            id: Uuid::new_v4(),
            tenant_id: TenantId::new("t-0123456789abcdef0123456789abcdef").unwrap(),
            tier: TenantTier::Business,
            until: day("2027-01-31"),
            reason: "contract 7".into(),
            given_by: PlanOperator {
                sub: "op-1".into(),
                name: Some("An Operator".into()),
            },
            given_at: Utc::now(),
            ended: None,
        };
        assert!(plan.holds_on(day("2027-01-31")));
        assert!(!plan.holds_on(day("2027-02-01")));
        assert!(!plan.ends_soon(day("2026-12-31")));
        assert!(plan.ends_soon(day("2027-01-01")));

        let told = plan.for_the_team(day("2027-01-01"));
        assert_eq!(
            told,
            json!({"tier": "business", "until": "2027-01-31", "ends_soon": true})
        );

        plan.ended = Some(PlanEnd {
            at: Utc::now(),
            by: plan.given_by.clone(),
            reason: "the contract ended".into(),
        });
        assert!(!plan.holds_on(day("2027-01-01")));
        assert_eq!(plan.record()["end_reason"], "the contract ended");
    }
}
