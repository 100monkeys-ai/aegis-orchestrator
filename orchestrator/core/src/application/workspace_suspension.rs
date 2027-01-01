// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether a workspace is suspended, for what starts by itself in it: its
//! schedules and its webhook sources (ADR-111, Update
//! `a-plan-ends-2026-12-23`, E4 to E6).
//!
//! A workspace has two statuses, and either closes it: the tenant registry's,
//! which an operator sets (ADR-073 §6), and a team's own, which follows what
//! is paid for it. Both are read here each time, and never from memory, so
//! that a due time or a delivery is decided by what holds now.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::team::TeamRepository;
use crate::domain::tenant::TenantId;

/// Why a suspended team's schedules and webhook sources are paused.
pub const TEAM_SUSPENDED: &str = "the team is suspended";

/// The same of a workspace that is no team's.
pub const WORKSPACE_SUSPENDED: &str = "the workspace is suspended";

/// Which of a workspace's two statuses closes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendedBy {
    /// An operator of the platform.
    Operator,
    /// Nothing pays for the team.
    Plan,
}

/// A workspace's suspension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suspension {
    pub by: SuspendedBy,
    pub since: DateTime<Utc>,
    team: bool,
}

impl Suspension {
    /// Why nothing starts, in words.
    pub fn sentence(&self) -> &'static str {
        if self.team {
            TEAM_SUSPENDED
        } else {
            WORKSPACE_SUSPENDED
        }
    }

    /// As a schedule or a webhook source is answered with it.
    pub fn shown(&self) -> Value {
        json!({ "reason": self.sentence(), "since": self.since })
    }
}

/// The two places a workspace's suspension is read in. A node without one of
/// them has no workspace suspended by it.
#[derive(Clone)]
pub struct Suspensions {
    tenants: Option<Arc<dyn TenantRepository>>,
    teams: Option<Arc<dyn TeamRepository>>,
}

impl Suspensions {
    pub fn new(
        tenants: Option<Arc<dyn TenantRepository>>,
        teams: Option<Arc<dyn TeamRepository>>,
    ) -> Self {
        Self { tenants, teams }
    }

    /// The suspension of `tenant_id` now; `None` when it is open. Where both
    /// statuses close a team the operator's is answered, as on every way in.
    pub async fn of(&self, tenant_id: &TenantId) -> Result<Option<Suspension>, RepositoryError> {
        let team = tenant_id.is_team();
        if let Some(tenants) = &self.tenants {
            let held = tenants.find_by_slug(tenant_id).await?;
            if let Some(since) = held.and_then(|tenant| tenant.suspended_since()) {
                return Ok(Some(Suspension {
                    by: SuspendedBy::Operator,
                    since,
                    team,
                }));
            }
        }
        let Some(teams) = self.teams.as_ref().filter(|_| team) else {
            return Ok(None);
        };
        let held = teams.find_by_tenant_id(tenant_id).await?;
        Ok(held
            .and_then(|team| team.suspended_since())
            .map(|since| Suspension {
                by: SuspendedBy::Plan,
                since,
                team,
            }))
    }
}
