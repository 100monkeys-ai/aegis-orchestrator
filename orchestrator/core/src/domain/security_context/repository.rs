// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SecurityContext Repository Trait (BC-12, ADR-035)
//!
//! Persistence contract for [`SecurityContext`] aggregates. Follows the Repository
//! pattern from AGENTS.md §Repository Patterns — one repository per aggregate root.
//!
//! The repository is filled from the configuration at every start of the
//! orchestrator and consulted at every agent attestation via [`crate::application::attestation_service::AttestationServiceImpl`].

use anyhow::Result;
use async_trait::async_trait;

use super::security_context::SecurityContext;
use crate::domain::shared_kernel::TenantId;

/// Persistence contract for [`SecurityContext`] aggregates.
///
/// # Implementations
///
/// - `crate::infrastructure::repositories::postgres_security_context::PostgresSecurityContextRepository`,
///   the table `security_contexts`, on a node with a database (DEC-168 C2).
/// - `crate::infrastructure::security_context::InMemorySecurityContextRepository`
///   on a node without one.
///
/// A context that is configured and cannot be read is closed: a lookup of its
/// name fails with `crate::domain::node_config::ClosedContext`.
#[async_trait]
pub trait SecurityContextRepository: Send + Sync {
    /// Look up a security context by its unique name.
    ///
    /// Returns `None` if no context with that name exists. Called during
    /// agent attestation to resolve the `spec.security_context` manifest field.
    async fn find_by_name(&self, name: &str) -> Result<Option<SecurityContext>>;

    /// Persist a security context (insert or update).
    ///
    /// Upserts by name — if a context with the same name already exists, it is
    /// replaced and `metadata.version` is incremented.
    async fn save(&self, context: SecurityContext) -> Result<()>;

    /// Return all registered security contexts.
    ///
    /// Used by the Zaru client's Architect component to enumerate available
    /// contexts when generating agent manifests.
    async fn list_all(&self) -> Result<Vec<SecurityContext>>;

    /// Delete a security context by name. Returns true if a context was removed.
    async fn delete(&self, name: &str) -> Result<bool>;

    /// The context `name` names for `tenant`: the global of that name, else
    /// the tenant's own (DEC-168 C2). Another tenant's is never returned. A
    /// store without tenants' contexts answers the global.
    async fn find_for_tenant(
        &self,
        _tenant: &TenantId,
        name: &str,
    ) -> Result<Option<SecurityContext>> {
        self.find_by_name(name).await
    }

    /// The contexts `tenant` may name: the globals and its own (DEC-168 C2,
    /// C5). A store without tenants' contexts answers the globals.
    async fn list_for_tenant(&self, _tenant: &TenantId) -> Result<Vec<SecurityContext>> {
        self.list_all().await
    }
}
