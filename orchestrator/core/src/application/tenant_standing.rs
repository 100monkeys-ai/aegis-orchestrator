// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether a tenant may act now (ADR-056; ADR-073 §6): its status in the
//! tenant registry, read by every way in. REST, gRPC, a SEAL attestation and
//! each call of a SEAL session ask here; a start of a run reads the registry
//! itself, as it must not go by a remembered answer.
//!
//! Only that a tenant is open is remembered, for the request path's TTL, and
//! it is forgotten on every node when the tenant is suspended or deleted
//! ([`super::request_context_cache::forget_on_team_events`]). So a tenant is
//! closed at once and is open again at its next request.

use std::sync::Arc;

use super::request_context_cache::TeamAccessCache;
use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::tenancy::{TenantStatus, TENANT_DELETED_MESSAGE, TENANT_SUSPENDED_MESSAGE};
use crate::domain::tenant::TenantId;

/// Why nothing may act in a tenant now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantRefusal {
    /// An operator suspended the tenant.
    Suspended,
    /// The tenant is deleted, and can be restored for a time or is erased.
    Deleted,
    /// The registry could not be read: never answered as if the tenant were
    /// open.
    Unread,
}

/// What a start of a run in `tenant_id` is refused with, suspended or deleted,
/// read from the registry now; `None` when it may start.
pub async fn closed_now(
    tenants: &dyn TenantRepository,
    tenant_id: &TenantId,
) -> Result<Option<&'static str>, RepositoryError> {
    Ok(match tenants.status_of(tenant_id).await? {
        Some(TenantStatus::Suspended) => Some(TENANT_SUSPENDED_MESSAGE),
        Some(TenantStatus::Deleted) => Some(TENANT_DELETED_MESSAGE),
        Some(TenantStatus::Active) | None => None,
    })
}

/// The tenant registry, and which tenants were found open a moment ago.
#[derive(Clone)]
pub struct TenantStandings {
    tenants: Arc<dyn TenantRepository>,
    remembered: Arc<TeamAccessCache>,
}

impl TenantStandings {
    pub fn new(tenants: Arc<dyn TenantRepository>, remembered: Arc<TeamAccessCache>) -> Self {
        Self {
            tenants,
            remembered,
        }
    }

    /// `None` when `tenant_id` may act now. The platform's own tenant is not
    /// read: it is where operators act, and it is never suspended. A tenant
    /// the registry does not hold is not suspended.
    pub async fn refusal(&self, tenant_id: &TenantId) -> Option<TenantRefusal> {
        if tenant_id.is_system() || self.remembered.tenant_is_open(tenant_id) {
            return None;
        }
        let read_at = self.remembered.generation();
        match self.tenants.status_of(tenant_id).await {
            Ok(Some(TenantStatus::Suspended)) => Some(TenantRefusal::Suspended),
            Ok(Some(TenantStatus::Deleted)) => Some(TenantRefusal::Deleted),
            Ok(Some(TenantStatus::Active) | None) => {
                self.remembered.remember_open_tenant(tenant_id, read_at);
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, tenant_id = %tenant_id, "a tenant's status could not be read");
                Some(TenantRefusal::Unread)
            }
        }
    }
}
