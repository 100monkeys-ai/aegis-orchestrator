// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Who answers a workflow run's Human gate
//!
//! A Human gate is answered by the person who started the run (AEGIS
//! ADR-141 CLAUSE-1158; Zaru ADR-0058 CLAUSE-546), or by an operator.
//! Both answer paths, `POST /v1/workflows/executions/{id}/signal` and
//! `aegis.workflow.signal`, check this after their tenant check and answer a
//! refused caller exactly as they answer a run they cannot see, so another
//! member of a team tenant learns nothing about the run (security W93: any
//! member of the run's team tenant could answer another member's gate by
//! calling the orchestrator directly).
//!
//! The starter is the execution's `initiating_user_sub`. A service account
//! never starts a run as a person and a workload never answers an approval
//! (`IdentityKind::Workload`), so neither answers a gate, whatever its
//! subject. A run that records no starter is answered by an operator alone.
//!
//! A run a workload started has no person as its starter. Its gate is
//! answered by the workspace's approvers, a personal workspace's person or a
//! team's owner and admins, as the workload's gated calls are (AEGIS ADR-141,
//! Update of 2026-12-31 on the gate of a workload's run). Who they are is
//! read from the team's memberships, so both answer paths ask
//! `ToolApprovalService::answers_workload_gates` beside [`may_answer_gate`].
//!
//! An `aegis:readonly` operator answers no gate at all (AEGIS DEC-73 c14,
//! CLAUSE-1075: it cannot approve or reject a human-approval request).

use crate::domain::iam::{IdentityKind, UserIdentity};

/// Whether `caller` may answer a Human gate of the run `started_by` names:
/// the person who started it, or an operator (`operator`, as the answer
/// path judges it: an operator identity, or a SEAL scope holding an operator
/// escalation).
pub fn may_answer_gate(
    started_by: Option<&str>,
    caller: Option<&UserIdentity>,
    operator: bool,
) -> bool {
    // AEGIS DEC-73 c14 (CLAUSE-1075): an `aegis:readonly` operator answers
    // no gate, as an operator or as the run's starter (ITEM-260).
    if let Some(UserIdentity {
        identity_kind: IdentityKind::Operator { aegis_role },
        ..
    }) = caller
    {
        if !aegis_role.decides_approvals() {
            return false;
        }
    }
    if operator {
        return true;
    }
    let Some(caller) = caller else {
        return false;
    };
    match caller.identity_kind {
        IdentityKind::ServiceAccount { .. } | IdentityKind::Workload { .. } => false,
        _ => started_by.is_some_and(|starter| starter == caller.sub),
    }
}

#[cfg(test)]
mod tests {
    use super::may_answer_gate;
    use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
    use crate::domain::tenant::TenantId;

    fn person(sub: &str) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: TenantId::for_consumer_user(sub).unwrap(),
            },
        }
    }

    #[test]
    fn the_starter_answers_and_another_member_does_not() {
        assert!(may_answer_gate(Some("a"), Some(&person("a")), false));
        assert!(!may_answer_gate(Some("a"), Some(&person("b")), false));
    }

    #[test]
    fn an_operator_answers_any_run_its_tenant_check_admits() {
        assert!(may_answer_gate(Some("a"), Some(&person("b")), true));
        assert!(may_answer_gate(None, None, true));
    }

    #[test]
    fn nobody_but_an_operator_answers_a_run_with_no_starter() {
        assert!(!may_answer_gate(None, Some(&person("a")), false));
        assert!(!may_answer_gate(Some("a"), None, false));
    }

    /// AEGIS DEC-73 c14 (CLAUSE-1075): `aegis:readonly` cannot approve or
    /// reject a human-approval request. A Readonly operator answers no gate,
    /// whether the answer path judges it an operator or it started the run
    /// itself; `aegis:operator` and `aegis:admin` still answer any run their
    /// tenant check admits (aegis-architecture ITEM-260).
    #[test]
    fn an_aegis_readonly_operator_answers_no_gate() {
        use crate::domain::iam::AegisRole;
        let operator = |role: AegisRole| {
            let mut identity = person("op");
            identity.identity_kind = IdentityKind::Operator { aegis_role: role };
            identity
        };
        let readonly = operator(AegisRole::Readonly);
        assert!(!may_answer_gate(Some("a"), Some(&readonly), true));
        assert!(!may_answer_gate(None, Some(&readonly), true));
        assert!(!may_answer_gate(Some("op"), Some(&readonly), false));
        assert!(!may_answer_gate(Some("op"), Some(&readonly), true));
        for role in [AegisRole::Admin, AegisRole::Operator] {
            assert!(may_answer_gate(
                Some("a"),
                Some(&operator(role.clone())),
                true
            ));
            assert!(may_answer_gate(None, Some(&operator(role)), true));
        }
    }

    #[test]
    fn a_service_account_or_a_workload_never_answers_even_under_the_starters_subject() {
        let mut service_account = person("a");
        service_account.identity_kind = IdentityKind::ServiceAccount {
            client_id: "a".to_string(),
        };
        assert!(!may_answer_gate(Some("a"), Some(&service_account), false));
        let mut workload = person("a");
        workload.identity_kind = IdentityKind::Workload {
            tenant_id: TenantId::for_consumer_user("a").unwrap(),
            binding: uuid::Uuid::nil(),
            issuer: uuid::Uuid::nil(),
        };
        assert!(!may_answer_gate(Some("a"), Some(&workload), false));
    }
}
