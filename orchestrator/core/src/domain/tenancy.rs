// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Tenant Entity (ADR-056)
//!
//! Represents a provisioned tenant in the AEGIS platform. Each tenant maps 1:1
//! to a Keycloak realm and an OpenBao namespace.

use crate::domain::tenant::TenantId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What everyone acting in a suspended tenant is told, on every way in
/// (ADR-073 §6).
pub const TENANT_SUSPENDED_MESSAGE: &str =
    "This workspace is suspended. An operator of the platform suspended it, and an operator can open it again.";

/// What everyone acting in a deleted tenant is told, on every way in.
pub const TENANT_DELETED_MESSAGE: &str = "This workspace has been deleted.";

/// Tenant lifecycle status
///
/// `Suspended` is an operator's act (ADR-073 §6) and closes any tenant. A
/// team has a status of its own beside it (`teams.status`, ADR-111), which
/// follows what is paid for the team. Neither changes the other, and either
/// closes the team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantStatus {
    Active,
    Suspended,
    Deleted,
}

/// Tenant tier classification (ADR-097, refined by ADR-111).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantTier {
    Free,
    Pro,
    Business,
    Enterprise,
    System,
}

impl TenantTier {
    /// Number of seats included in a subscription at this tier.
    ///
    /// Per ADR-111 (colony tier model): Business includes 5 seats, Enterprise
    /// includes 10. Free, Pro, and System include 0 — Free/Pro are personal
    /// tiers that cannot own a colony, and System is platform-internal.
    pub fn included_seats(&self) -> u32 {
        match self {
            TenantTier::Business => 5,
            TenantTier::Enterprise => 10,
            _ => 0,
        }
    }

    /// Whether this tier may own a colony (team tenant).
    ///
    /// Per ADR-111: only Business and Enterprise may provision colonies. Free
    /// and Pro are personal-only; System is never a user-facing tier.
    pub fn allows_colony(&self) -> bool {
        matches!(self, TenantTier::Business | TenantTier::Enterprise)
    }

    /// Canonical string form used as the Keycloak `zaru_tier` attribute value
    /// and as the persisted `tier` column on `tenant_subscriptions` rows.
    ///
    /// Single source of truth for the tier → string mapping. Centralizing here
    /// prevents drift between the `billing.rs` webhook handlers and the
    /// `EffectiveTierService` (ADR-111 Phase 3).
    pub fn as_keycloak_str(&self) -> &'static str {
        match self {
            TenantTier::Free => "free",
            TenantTier::Pro => "pro",
            TenantTier::Business => "business",
            TenantTier::Enterprise => "enterprise",
            TenantTier::System => "system",
        }
    }

    /// Rank for effective-tier computation via `max()`.
    ///
    /// System is incomparable in effect (it is the platform-internal tier and
    /// ranks above everything here), but callers computing an effective tier
    /// for a user-facing session must handle System explicitly — System users
    /// operate with implicit elevated privilege rather than through `max()`
    /// composition.
    pub fn rank(&self) -> u8 {
        match self {
            TenantTier::Free => 0,
            TenantTier::Pro => 1,
            TenantTier::Business => 2,
            TenantTier::Enterprise => 3,
            TenantTier::System => u8::MAX,
        }
    }
}

impl PartialOrd for TenantTier {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TenantTier {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

/// Tenant kind classification (ADR-056, extended by ADR-111).
///
/// Identifies the provenance and ownership model of a tenant.
///
/// - `Consumer` — per-user tenant provisioned under ADR-097 (`u-{uuid}`).
/// - `Enterprise` — enterprise tenant with a dedicated Keycloak realm (ADR-041).
/// - `Team` — shared tenant owned by a team; owns a Stripe subscription whose
///   seats cover active members. See ADR-111.
/// - `System` — platform-internal tenant (`aegis-system`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantKind {
    Consumer,
    Enterprise,
    Team,
    System,
}

impl TenantKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TenantKind::Consumer => "consumer",
            TenantKind::Enterprise => "enterprise",
            TenantKind::Team => "team",
            TenantKind::System => "system",
        }
    }
}

/// Discriminant for per-tenant resource quota types (ADR-056).
///
/// Used in `TenantEvent::TenantQuotaExceeded` and `TenantEvent::TenantQuotaUpdated`
/// to identify which quota was violated or changed without relying on stringly-typed fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantQuotaKind {
    ConcurrentExecutions,
    TotalAgents,
    StorageGb,
}

/// A run or an agent refused because the tenant has as many as its plan
/// allows (ADR-056). A service answers it as its error, so a transport reads
/// the cap from it rather than from the sentence. It names no tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanQuotaReached {
    pub kind: TenantQuotaKind,
    pub current: u64,
    pub limit: u64,
    /// Whether the tenant is a team's, whose plan its Owner decides.
    pub team: bool,
}

impl PlanQuotaReached {
    fn allowed_by(&self, quotas: &TenantQuotas) -> u64 {
        match self.kind {
            TenantQuotaKind::ConcurrentExecutions => u64::from(quotas.max_concurrent_executions),
            TenantQuotaKind::TotalAgents => u64::from(quotas.max_agents),
            TenantQuotaKind::StorageGb => quotas.max_storage_gb as u64,
        }
    }

    /// The lowest plan that allows more, with its number: a team's plans
    /// begin at Business. `None` on the highest plan.
    pub fn next_plan(&self) -> Option<(&'static str, u64)> {
        let plans = [
            (TenantTier::Pro, "Pro"),
            (TenantTier::Business, "Business"),
            (TenantTier::Enterprise, "Enterprise"),
        ];
        plans
            .into_iter()
            .skip(usize::from(self.team))
            .map(|(tier, name)| (name, self.allowed_by(&TenantQuotas::for_tier(&tier))))
            .find(|(_, allowed)| *allowed > self.limit)
    }

    /// The refusal as the fields of an answer.
    pub fn answer_fields(&self) -> serde_json::Value {
        serde_json::json!({
            "code": "quota_exceeded",
            "resource_type": match self.kind {
                TenantQuotaKind::ConcurrentExecutions => "concurrent_agent_runs",
                TenantQuotaKind::TotalAgents => "agents",
                TenantQuotaKind::StorageGb => "storage_gb",
            },
            "limit": self.limit,
            "current": self.current,
            "holder": "workspace",
            "team": self.team,
            "next_plan": self
                .next_plan()
                .map(|(name, limit)| serde_json::json!({ "name": name, "limit": limit })),
        })
    }
}

impl std::fmt::Display for PlanQuotaReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::domain::rate_limit::{grouped, next_plan_words};
        let (what, room) = match self.kind {
            TenantQuotaKind::ConcurrentExecutions => (
                "agent runs going at once",
                "Try again when one of them has ended.",
            ),
            TenantQuotaKind::TotalAgents => ("agents", "Archive one to add another."),
            TenantQuotaKind::StorageGb => ("GB of files", "Delete some to add more."),
        };
        write!(
            f,
            "Plan limit reached: this workspace may have {} {what}, and has as many. {room}{}",
            grouped(self.limit),
            next_plan_words(self.next_plan(), self.team)
        )
    }
}

impl std::error::Error for PlanQuotaReached {}

/// Per-tenant resource quotas
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantQuotas {
    pub max_concurrent_executions: u32,
    pub max_agents: u32,
    /// What the pricing page sells, in units of 1024^3 bytes. The files of a
    /// person on Free or Pro are held to it through `StorageTierLimits`,
    /// which reads it here.
    pub max_storage_gb: f64,
}

impl TenantQuotas {
    /// Return tier-specific default quotas (ADR-097).
    pub fn for_tier(tier: &TenantTier) -> Self {
        match tier {
            TenantTier::Free => Self {
                max_concurrent_executions: 2,
                max_agents: 5,
                max_storage_gb: 1.0,
            },
            TenantTier::Pro => Self {
                max_concurrent_executions: 10,
                max_agents: 50,
                max_storage_gb: 25.0,
            },
            TenantTier::Business => Self {
                max_concurrent_executions: 25,
                max_agents: 200,
                max_storage_gb: 50.0,
            },
            TenantTier::Enterprise => Self {
                max_concurrent_executions: 50,
                max_agents: 500,
                max_storage_gb: 100.0,
            },
            TenantTier::System => Self {
                max_concurrent_executions: u32::MAX,
                max_agents: u32::MAX,
                max_storage_gb: f64::MAX,
            },
        }
    }
}

impl Default for TenantQuotas {
    fn default() -> Self {
        Self {
            max_concurrent_executions: 50,
            max_agents: 500,
            max_storage_gb: 100.0,
        }
    }
}

/// Tenant aggregate — provisioned platform tenant
///
/// Each tenant owns a Keycloak realm and an OpenBao namespace.
/// Data isolation is enforced at the repository layer via `tenant_id` columns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tenant {
    pub slug: TenantId,
    pub display_name: String,
    pub status: TenantStatus,
    pub keycloak_realm: String,
    pub openbao_namespace: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

impl Tenant {
    pub fn new(
        slug: TenantId,
        display_name: String,
        keycloak_realm: String,
        openbao_namespace: String,
    ) -> Self {
        let now = Utc::now();
        Self {
            slug,
            display_name,
            status: TenantStatus::Active,
            keycloak_realm,
            openbao_namespace,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.status == TenantStatus::Active
    }

    pub fn suspend(&mut self) {
        self.status = TenantStatus::Suspended;
        self.updated_at = Utc::now();
    }

    /// When this tenant was suspended; `None` for one that is not. Its row is
    /// written again only when its status changes, so its last change is that.
    pub fn suspended_since(&self) -> Option<DateTime<Utc>> {
        (self.status == TenantStatus::Suspended).then_some(self.updated_at)
    }

    pub fn soft_delete(&mut self) {
        self.status = TenantStatus::Deleted;
        self.deleted_at = Some(Utc::now());
        self.updated_at = Utc::now();
    }

    /// Return `true` if this tenant is a team tenant (ADR-111).
    ///
    /// Team tenants are identified by the `t-{uuid}` slug prefix, matching the
    /// slug convention set out in ADR-111 §Decision. The prefix is the single
    /// source of truth — team tenants are materialized with `TenantKind::Team`
    /// and their slug always matches this pattern.
    pub fn is_team(&self) -> bool {
        self.slug.as_str().starts_with("t-")
    }

    /// Derive the [`TenantKind`] of this tenant from its slug (ADR-111).
    ///
    /// The kind is not persisted as a column on `tenants` today; it is
    /// reconstructed deterministically from the slug prefix. This matches the
    /// naming convention established by ADR-056 (`aegis-system`, `zaru-consumer`)
    /// and extended by ADR-097 (`u-{uuid}`) and ADR-111 (`t-{uuid}`).
    pub fn kind(&self) -> TenantKind {
        let s = self.slug.as_str();
        if s == "aegis-system" {
            TenantKind::System
        } else if s == "zaru-consumer" || s.starts_with("u-") {
            TenantKind::Consumer
        } else if s.starts_with("t-") {
            TenantKind::Team
        } else {
            TenantKind::Enterprise
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn included_seats_matrix() {
        // Per ADR-111: only Business (5) and Enterprise (10) include seats.
        assert_eq!(TenantTier::Free.included_seats(), 0);
        assert_eq!(TenantTier::Pro.included_seats(), 0);
        assert_eq!(TenantTier::Business.included_seats(), 5);
        assert_eq!(TenantTier::Enterprise.included_seats(), 10);
        assert_eq!(TenantTier::System.included_seats(), 0);
    }

    #[test]
    fn allows_colony_matrix() {
        assert!(!TenantTier::Free.allows_colony());
        assert!(!TenantTier::Pro.allows_colony());
        assert!(TenantTier::Business.allows_colony());
        assert!(TenantTier::Enterprise.allows_colony());
        assert!(!TenantTier::System.allows_colony());
    }

    #[test]
    fn tier_ordering_is_free_pro_business_enterprise() {
        // `max()` composition is how Phase 3's EffectiveTierService lifts a
        // personal tier to a covering colony tier. Assert the ordering backs it.
        assert_eq!(
            std::cmp::max(TenantTier::Free, TenantTier::Pro),
            TenantTier::Pro
        );
        assert_eq!(
            std::cmp::max(TenantTier::Pro, TenantTier::Business),
            TenantTier::Business
        );
        assert_eq!(
            std::cmp::max(TenantTier::Business, TenantTier::Enterprise),
            TenantTier::Enterprise
        );
        assert!(TenantTier::Free < TenantTier::Pro);
        assert!(TenantTier::Pro < TenantTier::Business);
        assert!(TenantTier::Business < TenantTier::Enterprise);
        // System ranks above all — incomparable in intent but deterministic.
        assert!(TenantTier::Enterprise < TenantTier::System);
    }
}

#[cfg(test)]
mod plan_quota_tests {
    use super::*;

    fn reached(kind: TenantQuotaKind, limit: u64, team: bool) -> PlanQuotaReached {
        PlanQuotaReached {
            kind,
            current: limit,
            limit,
            team,
        }
    }

    /// zaru ITEM-2023: a plan's cap says its number, what makes room and
    /// what the next plan allows, as a limit over time does.
    #[test]
    fn a_reached_cap_says_its_number_what_makes_room_and_the_next_plan() {
        assert_eq!(
            reached(TenantQuotaKind::ConcurrentExecutions, 2, false).to_string(),
            "Plan limit reached: this workspace may have 2 agent runs going at once, and has \
             as many. Try again when one of them has ended. The Pro plan allows 10."
        );
        assert_eq!(
            reached(TenantQuotaKind::TotalAgents, 5, true).to_string(),
            "Plan limit reached: this workspace may have 5 agents, and has as many. Archive one \
             to add another. The Business plan allows 200, and an Owner of the team can change \
             its plan."
        );
    }

    #[test]
    fn the_next_plan_is_read_from_the_quotas_themselves() {
        let runs = |tier| u64::from(TenantQuotas::for_tier(&tier).max_concurrent_executions);
        let next =
            |limit, team| reached(TenantQuotaKind::ConcurrentExecutions, limit, team).next_plan();
        let free = runs(TenantTier::Free);
        assert_eq!(next(free, false), Some(("Pro", runs(TenantTier::Pro))));
        assert_eq!(
            next(free, true),
            Some(("Business", runs(TenantTier::Business)))
        );
        assert_eq!(next(runs(TenantTier::Enterprise), false), None);
    }

    #[test]
    fn a_reached_cap_answers_its_fields() {
        assert_eq!(
            reached(TenantQuotaKind::ConcurrentExecutions, 2, false).answer_fields(),
            serde_json::json!({
                "code": "quota_exceeded",
                "resource_type": "concurrent_agent_runs",
                "limit": 2,
                "current": 2,
                "holder": "workspace",
                "team": false,
                "next_plan": { "name": "Pro", "limit": 10 },
            })
        );
    }
}
