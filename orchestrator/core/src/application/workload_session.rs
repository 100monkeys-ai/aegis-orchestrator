// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A workload's SEAL session (AEGIS ADR-164 W5, W6): whether the binding its
//! machine token named still stands, read at its attestation and again at
//! every call of the session.
//!
//! There is no revocation list. A session's reach ends with its binding: the
//! binding revised (its revision moved past the token's), withdrawn or
//! deleted, its issuer withdrawn or deleted, or the binding's profile
//! deleted, refuses the session's next call.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::profile::{ProfileId, ProfileRepository};
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{Binding, RegistryStatus, WorkloadIdentityRepository};
use crate::domain::workload_identity_exchange::WorkloadInitiator;

/// Why a workload's call is refused when its binding no longer stands.
pub const BINDING_WITHDRAWN: &str =
    "This workload's binding was changed or withdrawn; exchange a fresh token.";

/// Whether a workload's binding stands now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkloadStanding {
    /// The binding is active at the revision the token named, its issuer is
    /// active and its profile exists.
    Stands,
    /// Any of those no longer holds.
    Withdrawn,
    /// The registry or the profiles could not be read; nothing is decided.
    Unavailable(String),
}

/// Reads whether a workload's binding stands.
#[async_trait]
pub trait WorkloadSessions: Send + Sync {
    async fn standing(&self, tenant: &TenantId, workload: &WorkloadInitiator) -> WorkloadStanding;
}

/// [`WorkloadSessions`] over the workspace's registry and its profiles.
pub struct RegistryWorkloadSessions {
    registry: Arc<dyn WorkloadIdentityRepository>,
    profiles: Arc<dyn ProfileRepository>,
}

impl RegistryWorkloadSessions {
    pub fn new(
        registry: Arc<dyn WorkloadIdentityRepository>,
        profiles: Arc<dyn ProfileRepository>,
    ) -> Self {
        Self { registry, profiles }
    }

    async fn binding(
        &self,
        tenant: &TenantId,
        workload: &WorkloadInitiator,
    ) -> Result<Option<Binding>, String> {
        let Some(binding) = self
            .registry
            .find_binding_by_id(tenant, workload.binding.id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if binding.spec.status != RegistryStatus::Active
            || binding.revision != workload.binding.revision
            || binding.issuer_id != workload.issuer
        {
            return Ok(None);
        }
        let issuer_active = self
            .registry
            .list_issuers(tenant)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .any(|i| i.id == binding.issuer_id && i.spec.status == RegistryStatus::Active);
        Ok(issuer_active.then_some(binding))
    }
}

#[async_trait]
impl WorkloadSessions for RegistryWorkloadSessions {
    async fn standing(&self, tenant: &TenantId, workload: &WorkloadInitiator) -> WorkloadStanding {
        let binding = match self.binding(tenant, workload).await {
            Ok(Some(binding)) => binding,
            Ok(None) => return WorkloadStanding::Withdrawn,
            Err(e) => return WorkloadStanding::Unavailable(e),
        };
        match self.profiles.find(&ProfileId(binding.spec.profile)).await {
            Ok(Some(profile)) if &profile.tenant_id == tenant && profile.deleted_at.is_none() => {
                WorkloadStanding::Stands
            }
            Ok(_) => WorkloadStanding::Withdrawn,
            Err(e) => WorkloadStanding::Unavailable(e.to_string()),
        }
    }
}
