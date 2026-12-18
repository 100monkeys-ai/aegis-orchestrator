// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Shared requester identity for scope-change authorization checks (ADR-076).
//!
//! Extracted from `workflow_scope` so both `AgentScopeService` and
//! `WorkflowScopeService` can share the same authorization logic.

use crate::domain::tenant::TenantId;

/// Requester identity for authorization checks.
pub struct ScopeChangeRequester {
    pub user_id: String,
    pub tenant_id: TenantId,
    /// Whether the authenticated identity is an operator (AEGIS
    /// security-audits/020). Set only from the identity the request was
    /// authenticated as, never from a role a caller names: a scope change to
    /// or from global is an operator's alone.
    pub operator: bool,
}
