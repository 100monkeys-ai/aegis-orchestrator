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
    /// Whether the authenticated identity may change a scope (AEGIS
    /// security-audits/020): an operator whose role is `aegis:operator` or
    /// `aegis:admin`, never `aegis:readonly` (AEGIS DEC-97 c4, DEC-76 c5). Set
    /// only from the identity the request was authenticated as, never from a
    /// role a caller names: a scope change to or from global is theirs alone.
    pub operator: bool,
}
