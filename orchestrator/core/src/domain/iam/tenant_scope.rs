// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # TenantScope — authoritative tenant binding for tool dispatch
//!
//! `TenantScope` carries the tenant proven by the SEAL session / inner-loop
//! parent execution together with the caller's `IdentityKind`. It is constructed
//! once at the dispatch boundary and threaded through every `aegis.*` tool
//! handler. Tool handlers MUST NOT read `tenant_id` from raw arguments —
//! they MUST call `ToolInvocationService::enforce_tenant_arg`
//! against the `TenantScope` to either inject the authenticated tenant
//! (when absent) or reject a mismatched caller-supplied value.
//!
//! Per ADR-097 the caller's `tenant_id` is the only source of truth. Per
//! ADR-100 a `ServiceAccount` identity may delegate to a different tenant
//! by supplying the value in `args.tenant_id`; all other identity kinds
//! must match the authenticated tenant exactly.

use super::{AegisRole, IdentityKind};
use crate::domain::tenant::TenantId;

/// Authoritative tenant scope for a single tool dispatch.
///
/// Constructed at the SEAL or inner-loop dispatch entry point from the
/// authenticated identity. Treated as immutable for the duration of the
/// dispatch.
#[derive(Debug, Clone)]
pub struct TenantScope {
    /// The tenant proven by the authenticated identity (SEAL session
    /// `tenant_id` or parent-execution `tenant_id`). All `aegis.*` tool
    /// handlers MUST scope their queries to this value.
    pub authenticated_tenant: TenantId,
    /// The kind of identity that authenticated the dispatch. Used to gate
    /// ADR-100 service-account delegation when a tool argument supplies a
    /// `tenant_id` different from `authenticated_tenant`.
    pub identity_kind: IdentityKind,
    /// The operator escalation the dispatch runs under, when its SEAL
    /// session was attested by an escalated API key (AEGIS ADR-129 D14,
    /// D17). `authenticated_tenant` is then the key's home tenant.
    pub operator_escalation: Option<EscalationScope>,
    /// The workload the dispatch acts for (AEGIS ADR-164 W6, W9): its SEAL
    /// session's, or the run's it started. Its gated calls wait for a person
    /// of the workspace and pass on no standing allow, and a run it starts
    /// records it.
    pub workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
    /// The SEAL envelope the dispatch was called with (AEGIS ADR-167 D1): a
    /// run this call starts keeps it on its start record. `None` for a call
    /// no envelope carried, a run's own agents' calls among them.
    pub seal_attestation: Option<crate::domain::seal_session::SealStartAttestation>,
    /// The scopes of the API key the dispatch acts on (aa ITEM-417): its SEAL
    /// session's, or those the run that makes the call carries. What it
    /// starts carries them. `None` when no key is behind it.
    pub key_scopes: Option<Vec<String>>,
    /// Whether a person makes the call on their own sign-in to Zaru, at the
    /// action's own REST route, as a page of Zaru's does. `false` for every
    /// other call: a chat's, an API key's, a machine's, a run's and one on a
    /// sign-in with another client among them.
    pub own_sign_in_at_route: bool,
    /// Whether the dispatch is the run of a stored call whose card a person
    /// answered with a yes. `false` for every call the approval gate let
    /// through without asking, and for one of a tool that has no gate.
    pub card_answered: bool,
    /// The kind of caller the dispatch's session or run recorded. A service
    /// account and a company's member are rebuilt as consumers in
    /// `identity_kind`; this tells them apart. It decides only which runs of
    /// an agent a call is shown, and no permission. `None` where nothing was
    /// recorded, as for a workflow's agent state.
    pub recorded_kind: Option<IdentityKind>,
}

/// What an active operator escalation adds to a dispatch (AEGIS ADR-129
/// D17): reads of every tenant's executions, and, for `aegis:admin` alone,
/// naming one other tenant in `tenant_id`.
#[derive(Debug, Clone, PartialEq)]
pub struct EscalationScope {
    pub aegis_role: AegisRole,
}

impl TenantScope {
    /// Construct a new `TenantScope` from an already-authenticated tenant
    /// and the caller's identity classification.
    pub fn new(authenticated_tenant: TenantId, identity_kind: IdentityKind) -> Self {
        Self {
            authenticated_tenant,
            identity_kind,
            operator_escalation: None,
            workload: None,
            seal_attestation: None,
            key_scopes: None,
            own_sign_in_at_route: false,
            card_answered: false,
            recorded_kind: None,
        }
    }

    /// The same scope, with the kind of caller its session or run recorded.
    pub fn with_recorded_kind(mut self, recorded_kind: Option<IdentityKind>) -> Self {
        self.recorded_kind = recorded_kind;
        self
    }

    /// The same scope, held to an API key's scopes (aa ITEM-417).
    pub fn with_key_scopes(mut self, key_scopes: Option<Vec<String>>) -> Self {
        self.key_scopes = key_scopes;
        self
    }

    /// The same scope, acting for a workload (AEGIS ADR-164 W6, W9).
    pub fn with_workload(
        mut self,
        workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
    ) -> Self {
        self.workload = workload;
        self
    }

    /// The same scope, called with the SEAL envelope `attestation` names
    /// (AEGIS ADR-167 D1).
    pub fn with_seal_attestation(
        mut self,
        attestation: Option<crate::domain::seal_session::SealStartAttestation>,
    ) -> Self {
        self.seal_attestation = attestation;
        self
    }

    /// The same scope, for a call a person makes on their own sign-in at the
    /// action's own REST route, or not.
    pub fn with_own_sign_in_at_route(mut self, own_sign_in_at_route: bool) -> Self {
        self.own_sign_in_at_route = own_sign_in_at_route;
        self
    }

    /// The same scope, for the run of a stored call on a person's yes.
    pub fn with_card_answered(mut self) -> Self {
        self.card_answered = true;
        self
    }

    /// The same scope, running under an active operator escalation.
    pub fn with_operator_escalation(mut self, escalation: EscalationScope) -> Self {
        self.operator_escalation = Some(escalation);
        self
    }

    /// The workload identity binding the dispatch acts for and its issuer,
    /// whether the scope names the workload or its caller's kind does alone.
    /// The binding is what tells two workloads apart: every binding of an
    /// issuer has the same subject.
    pub fn workload_binding(&self) -> Option<(uuid::Uuid, uuid::Uuid)> {
        if let Some(workload) = &self.workload {
            return Some((workload.binding.id, workload.issuer));
        }
        match &self.identity_kind {
            IdentityKind::Workload {
                binding, issuer, ..
            } => Some((*binding, *issuer)),
            _ => None,
        }
    }

    /// Whether the dispatch runs under an active operator escalation
    /// (AEGIS ADR-129 D17: reads of any tenant's execution by its id, and
    /// the all-tenant list).
    pub fn is_escalated(&self) -> bool {
        self.operator_escalation.is_some()
    }

    /// Whether the caller may name another tenant in `tenant_id` as an
    /// escalated operator: `aegis:admin` only, the tool-path equivalent of
    /// `X-Aegis-Tenant` (AEGIS ADR-129 D17; ADR-056).
    pub fn may_name_tenant_as_admin(&self) -> bool {
        matches!(
            self.operator_escalation,
            Some(EscalationScope {
                aegis_role: AegisRole::Admin
            })
        )
    }

    /// Returns `true` when the caller is a service account permitted to
    /// delegate to a different tenant via the `tenant_id` tool argument
    /// (ADR-100).
    pub fn may_delegate(&self) -> bool {
        matches!(self.identity_kind, IdentityKind::ServiceAccount { .. })
    }

    /// The tenant a run this dispatch starts runs in, read from the run's
    /// input as `do_start_execution` reads it (`tenant_id`, or a legacy
    /// `tenant`), admitted by the rule `enforce_tenant_arg` applies to a tool's
    /// `tenant_id` argument (ADR-097, ADR-100, AEGIS ADR-129 D17): absent, it
    /// is `authenticated_tenant`; present, it must be that tenant, unless the
    /// caller may delegate or may name a tenant as an escalated `aegis:admin`.
    /// Any other tenant answers the refusal's sentence (ITEM-116, ITEM-174).
    pub fn admit_run_tenant(&self, input: &serde_json::Value) -> Result<TenantId, String> {
        let named = input
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .or_else(|| input.get("tenant").and_then(|v| v.as_str()));
        let Some(raw) = named else {
            return Ok(self.authenticated_tenant.clone());
        };
        let tenant = TenantId::from_string(raw)
            .map_err(|e| format!("invalid tenant identifier '{raw}': {e}"))?;
        if tenant == self.authenticated_tenant
            || self.may_delegate()
            || self.may_name_tenant_as_admin()
        {
            Ok(tenant)
        } else {
            Err(format!(
                "the run names tenant '{}', which is not the caller's verified tenant '{}'",
                tenant.as_str(),
                self.authenticated_tenant.as_str()
            ))
        }
    }

    /// Whether the dispatch was authenticated as an operator: an operator
    /// identity, or a SEAL session attested by an operator-escalated API key
    /// (AEGIS ADR-129 D17). Only an operator writes a global workflow or agent
    /// (AEGIS security-audits/020); a service account is not one.
    pub fn is_operator(&self) -> bool {
        matches!(self.identity_kind, IdentityKind::Operator { .. })
            || self.operator_escalation.is_some()
    }

    /// Whether the dispatch may change a workflow's or an agent's scope: an
    /// operator identity, or an escalation, whose role
    /// [`AegisRole::changes_scope`] (`aegis:operator` or `aegis:admin`;
    /// AEGIS DEC-97 c4, DEC-76 c5). An `aegis:readonly` operator is an
    /// operator for reads, never for a scope change.
    pub fn changes_scope(&self) -> bool {
        let by_identity = match &self.identity_kind {
            IdentityKind::Operator { aegis_role } => aegis_role.changes_scope(),
            _ => false,
        };
        by_identity
            || self
                .operator_escalation
                .as_ref()
                .is_some_and(|escalation| escalation.aegis_role.changes_scope())
    }

    /// Whether the dispatch answers a human-approval request as an operator
    /// (a workflow run's Human gate over `aegis.workflow.signal`): an operator
    /// identity, or an escalation, whose role [`AegisRole::decides_approvals`]
    /// (`aegis:operator` or `aegis:admin`). An `aegis:readonly` identity or
    /// escalation is an operator for reads only (AEGIS DEC-73 c14,
    /// CLAUSE-1075; aegis-architecture ITEM-260).
    pub fn decides_approvals(&self) -> bool {
        let by_identity = match &self.identity_kind {
            IdentityKind::Operator { aegis_role } => aegis_role.decides_approvals(),
            _ => false,
        };
        by_identity
            || self
                .operator_escalation
                .as_ref()
                .is_some_and(|escalation| escalation.aegis_role.decides_approvals())
    }
}
