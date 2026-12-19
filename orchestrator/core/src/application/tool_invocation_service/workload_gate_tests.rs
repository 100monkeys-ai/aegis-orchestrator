// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A workload's SEAL session and the runs it starts, through the real
//! `ToolInvocationService` and `ToolApprovalService` (AEGIS ADR-164 W6, W9):
//! its binding's profile bounds every call, a revised binding or a deleted
//! profile refuses the next one, and every gated call waits for a card the
//! workspace's people answer, on no standing allow and never "always".

use super::approval_gate_tests::{
    declared_contract, direct, harness, harness_gating, harness_workload, pending_id, Harness, USER,
};
use super::*;
use crate::application::profile_service::{ProfileAdmission, ProfileError, RunProfiles};
use crate::application::tool_approval_service::ToolApprovalError;
use crate::application::workload_session::BINDING_WITHDRAWN;
use crate::domain::execution::ExecutionId;
use crate::domain::profile::{Profile, ProfileId, ProfileRepository, ToolAllowList, ToolPattern};
use crate::domain::seal_session::{AttestingCredential, SessionStatus};
use crate::domain::tool_approval::{
    ToolApprovalDecision, ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId,
    ToolApprovalRepository, ToolApprovalStatus,
};
use crate::domain::workload_identity::{
    tenant_audience, Binding, BindingSpec, IssuerKind, IssuerSpec, RegistryStatus,
    WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
};
use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
use crate::infrastructure::repositories::postgres_profile::InMemoryProfileRepository;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use async_trait::async_trait;
use serde_json::json;

const APPLY: &str = "aegis.host_state.apply";
const PLAN: &str = "aegis.host_state.plan";

/// The profiles of the harness's registry, read as their owners read them.
struct RepoProfiles(Arc<InMemoryProfileRepository>);

impl RepoProfiles {
    async fn owned(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<Profile, ProfileError> {
        match self.0.find(&ProfileId(id)).await {
            Ok(Some(p)) if &p.tenant_id == tenant && Some(p.user_sub.as_str()) == person => Ok(p),
            _ => Err(ProfileError::NotFound),
        }
    }
}

#[async_trait]
impl RunProfiles for RepoProfiles {
    async fn contexts_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        self.owned(tenant, person, id).await?;
        Ok(serde_json::Map::new())
    }
    async fn admission_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        let p = self.owned(tenant, person, id).await?;
        Ok(ProfileAdmission {
            tools: p.tools,
            families: vec![],
        })
    }
    async fn owner_of(&self, tenant: &TenantId, id: uuid::Uuid) -> Option<String> {
        match self.0.find(&ProfileId(id)).await {
            Ok(Some(p)) if &p.tenant_id == tenant => Some(p.user_sub),
            _ => None,
        }
    }
}

/// A workload of the harness's tenant: its binding's profile, the binding
/// and its issuer, in the harness's registry.
struct Workload {
    profile: uuid::Uuid,
    binding: Binding,
}

impl Workload {
    fn initiator(&self) -> WorkloadInitiator {
        WorkloadInitiator {
            binding: MachineTokenBinding {
                id: self.binding.id,
                revision: self.binding.revision,
            },
            issuer: self.binding.issuer_id,
            src: json!({
                "repository": "acme/app",
                "ref": "refs/heads/main",
                "sha": "9f8e7d6c5b4a3210",
                "run_url": "https://github.com/acme/app/actions/runs/7",
            }),
        }
    }
}

fn binding_spec(profile: uuid::Uuid) -> BindingSpec {
    serde_json::from_value(json!({
        "name": "deploy",
        "claim_matches": { "repository_id": "123", "ref": "refs/heads/main" },
        "profile": profile,
        "security_context": "gate-test-context",
        "vault_paths": [],
    }))
    .unwrap()
}

/// `h` with profiles read from its registry, and a workload whose
/// binding's profile, owned by `USER`, lists `tools`.
async fn on_workload(mut h: Harness, tools: &[&str]) -> (Harness, Workload) {
    h.service = h
        .service
        .with_profiles(Arc::new(RepoProfiles(h.identity_profiles.clone())));
    let now = chrono::Utc::now();
    let profile = Profile {
        id: ProfileId::new(),
        tenant_id: h.tenant.clone(),
        user_sub: USER.to_string(),
        name: "deploy".to_string(),
        bindings: vec![],
        tools: ToolAllowList(
            tools
                .iter()
                .map(|t| ToolPattern::parse(t).unwrap())
                .collect(),
        ),
        repository: None,
        notes_workspace: None,
        instructions: None,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    };
    h.identity_profiles.insert(&profile).await.unwrap();
    let issuer = h
        .identity_repo
        .put_issuer(
            &h.tenant,
            &IssuerSpec {
                name: "github".into(),
                issuer: GITHUB_ACTIONS_ISSUER.into(),
                jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
                kind: IssuerKind::Github,
                audience: tenant_audience("https://api.test.example", &h.tenant),
                algorithms: vec!["RS256".into()],
                max_token_lifetime_seconds: 3600,
                run_url_template: None,
                status: RegistryStatus::Active,
            },
            USER,
        )
        .await
        .unwrap()
        .after
        .unwrap();
    let binding = h
        .identity_repo
        .put_binding(&h.tenant, issuer.id, &binding_spec(profile.id.0), USER)
        .await
        .unwrap()
        .after
        .unwrap();
    (
        h,
        Workload {
            profile: profile.id.0,
            binding,
        },
    )
}

impl Harness {
    /// A session a machine token attested for `w`, as `/v1/seal/attest`
    /// saves one: the workload's subject, its kind, its binding and profile.
    async fn workload_session(&self, w: &Workload) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let initiator = w.initiator();
        let sub = initiator.subject(&self.tenant);
        let identity = initiator.identity(&sub, &self.tenant);
        let session = crate::domain::seal_session::SealSession::new(
            self.agent_id,
            ExecutionId::new(),
            vec![],
            token.clone(),
            crate::domain::security_context::SecurityContext {
                name: "gate-test-context".to_string(),
                description: "gate test".to_string(),
                capabilities: vec![crate::domain::security_context::Capability {
                    tool_pattern: "aegis.*".to_string(),
                    path_allowlist: None,
                    command_allowlist: None,
                    subcommand_allowlist: None,
                    domain_allowlist: None,
                    max_response_size: None,
                    rate_limit: None,
                    max_concurrent: None,
                }],
                deny_list: vec![],
                metadata: crate::domain::security_context::SecurityContextMetadata {
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                    version: 1,
                },
            },
            self.tenant.clone(),
        )
        .with_principal_metadata(Some(sub.clone()), Some(sub), None, None)
        .with_caller_identity_kind(Some(identity.identity_kind))
        .with_attesting_credential(AttestingCredential::Workload {
            profile: w.profile,
            binding: w.binding.id,
        })
        .with_workload(initiator);
        self.sessions.save(session).await.unwrap();
        token
    }

    /// An "always allow" of `tool` on the binding `b-1` for `user_sub`, in
    /// `profile` or in none.
    async fn standing_allow(&self, user_sub: &str, tool: &str, profile: Option<uuid::Uuid>) {
        self.repo
            .insert_policy(&ToolApprovalPolicy {
                id: ToolApprovalPolicyId::new(),
                tenant_id: self.tenant.clone(),
                user_sub: user_sub.to_string(),
                tool_name: tool.to_string(),
                binding_id: Some("b-1".to_string()),
                profile_id: profile,
                effect: ToolApprovalPolicyEffect::Allow,
                created_at: chrono::Utc::now(),
                created_by: user_sub.to_string(),
                revoked_at: None,
            })
            .await
            .unwrap();
    }
}

/// A host state's arguments, on the binding `b-1`.
fn state_args() -> Value {
    json!({ "name": "web", "account": "b-1" })
}

fn not_in_profile(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(e) if e.refusal().code == "TOOL_NOT_IN_PROFILE")
}

fn withdrawn(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(
        answer,
        Err(SealSessionError::SessionInactive(SessionStatus::Revoked { reason }))
            if reason == BINDING_WITHDRAWN
    )
}

/// The binding's profile bounds every call of a workload's session: a tool
/// it does not list is refused 403 `TOOL_NOT_IN_PROFILE`; one it lists is
/// not refused by it.
#[tokio::test]
async fn a_tool_outside_the_bindings_profile_is_refused() {
    let (h, w) = on_workload(harness().await, &[PLAN]).await;
    let token = h.workload_session(&w).await;
    let refused = h.route_tool(&token, APPLY, state_args(), None).await;
    assert!(not_in_profile(&refused), "{refused:?}");
    let admitted = h.route_tool(&token, PLAN, state_args(), None).await;
    assert!(!not_in_profile(&admitted), "{admitted:?}");
    assert!(!withdrawn(&admitted), "{admitted:?}");
}

/// A binding revised since the token refuses the session's next call; so
/// does a deleted binding.
#[tokio::test]
async fn a_revised_or_deleted_binding_refuses_the_next_call() {
    let (h, w) = on_workload(harness().await, &[PLAN]).await;
    let token = h.workload_session(&w).await;
    let first = h.route_tool(&token, PLAN, state_args(), None).await;
    assert!(!withdrawn(&first), "{first:?}");

    h.identity_repo
        .put_binding(
            &h.tenant,
            w.binding.issuer_id,
            &binding_spec(w.profile),
            USER,
        )
        .await
        .unwrap();
    let revised = h.route_tool(&token, PLAN, state_args(), None).await;
    assert!(
        withdrawn(&revised),
        "a revised binding let a call through: {revised:?}"
    );

    let (h, w) = on_workload(harness().await, &[PLAN]).await;
    let token = h.workload_session(&w).await;
    h.identity_repo
        .delete_binding(&h.tenant, w.binding.issuer_id, "deploy", USER)
        .await
        .unwrap();
    let deleted = h.route_tool(&token, PLAN, state_args(), None).await;
    assert!(
        withdrawn(&deleted),
        "a deleted binding let a call through: {deleted:?}"
    );
}

/// The binding's profile deleted refuses the session's next call.
#[tokio::test]
async fn a_deleted_profile_refuses_the_next_call() {
    let (h, w) = on_workload(harness().await, &[PLAN]).await;
    let token = h.workload_session(&w).await;
    h.identity_profiles
        .delete(&ProfileId(w.profile), chrono::Utc::now())
        .await
        .unwrap();
    let answer = h.route_tool(&token, PLAN, state_args(), None).await;
    assert!(
        withdrawn(&answer),
        "a deleted profile let a call through: {answer:?}"
    );
}

/// The gate harness gating `aegis.host_state.apply`.
async fn gating_apply() -> Harness {
    harness_gating(
        "aegis.*",
        Arc::new(InMemoryToolApprovalRepository::new()),
        declared_contract(),
        APPLY,
    )
    .await
}

/// A workload session's own call has no manifest and no person, so no
/// person's standing allow admits it (AEGIS ADR-164 P4, as ruled with the
/// Update of 2026-12-16; a run's call follows its manifest version instead,
/// tests/workflow_approvals_tests.rs). The binding's profile and every
/// person hold "always allow" on `aegis.host_state.apply`, and the
/// workload's own subject too; its call still waits, its card carrying the
/// binding, the commit and the run. An API key's session on the same profile
/// proceeds on the allow as today.
#[tokio::test]
async fn no_standing_allow_passes_a_workloads_gate_and_a_keys_session_proceeds_as_today() {
    let (h, w) = on_workload(gating_apply().await, &[APPLY]).await;
    let workload_sub = w.initiator().subject(&h.tenant);
    for user in [USER, "user-2", workload_sub.as_str()] {
        h.standing_allow(user, APPLY, Some(w.profile)).await;
        h.standing_allow(user, APPLY, None).await;
    }

    let token = h.workload_session(&w).await;
    let held = h
        .route_tool(&token, APPLY, state_args(), None)
        .await
        .expect("the call answers");
    assert_eq!(held["status"], "approval_pending", "{held}");
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].status, ToolApprovalStatus::Pending);
    assert_eq!(rows[0].policy_id, None);
    assert_eq!(rows[0].workload_initiator.as_ref(), Some(&w.initiator()));
    let card = rows[0].workload_initiator.as_ref().unwrap().card();
    assert_eq!(card["binding"]["id"], json!(w.binding.id));
    assert_eq!(card["binding"]["revision"], json!(w.binding.revision));
    assert_eq!(card["sha"], "9f8e7d6c5b4a3210");
    assert_eq!(
        card["run_url"],
        "https://github.com/acme/app/actions/runs/7"
    );

    let keyed = h
        .session_by(
            ExecutionId::new(),
            AttestingCredential::ApiKey {
                profile: Some(w.profile),
            },
        )
        .await;
    let _ = h.route_tool(&keyed, APPLY, state_args(), None).await;
    let auto: Vec<_> = h
        .rows()
        .await
        .into_iter()
        .filter(|r| r.status == ToolApprovalStatus::AutoAllowed)
        .collect();
    assert_eq!(
        auto.len(),
        1,
        "the key's call proceeds on its allow: {auto:?}"
    );
    assert_eq!(auto[0].user_sub, USER);
    assert!(auto[0].workload_initiator.is_none());
}

/// A workload's held call takes no "always" answer, either way; the
/// workspace's person answers it once; another person cannot see it.
#[tokio::test]
async fn a_workloads_call_takes_no_always_and_only_the_workspaces_people_answer_it() {
    let (h, w) = on_workload(gating_apply().await, &[APPLY]).await;
    let token = h.workload_session(&w).await;
    let value = h
        .route_tool(&token, APPLY, state_args(), None)
        .await
        .expect("the call answers");
    let id = crate::domain::tool_approval::ToolApprovalId::from_string(
        value["approval_id"].as_str().unwrap(),
    )
    .unwrap();

    for always in [
        ToolApprovalDecision::Always,
        ToolApprovalDecision::AlwaysDeny,
    ] {
        let refused = h.decide(id, always).await;
        assert!(
            matches!(refused, Err(ToolApprovalError::WorkloadStandingChoice)),
            "{refused:?}"
        );
    }
    assert!(h
        .approvals
        .list_policies(&h.tenant, USER)
        .await
        .unwrap()
        .is_empty());

    let stranger = h
        .approvals
        .decide(
            id,
            &h.tenant,
            "user-2",
            ToolApprovalDecision::Once,
            &h.service,
        )
        .await;
    assert!(
        matches!(stranger, Err(ToolApprovalError::NotFound)),
        "{stranger:?}"
    );

    let answered = h.decide(id, ToolApprovalDecision::Deny).await.unwrap();
    assert_eq!(answered.status, ToolApprovalStatus::Denied);
    assert_eq!(answered.decided_by.as_deref(), Some(USER));
}

/// A team workspace's workload is answered by its managers only: exactly
/// whom `authorize` admits.
#[tokio::test]
async fn a_teams_workload_is_answered_by_its_managers() {
    use crate::application::tool_approval_service::WorkloadApprovers;
    let h = harness().await;
    let team = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let approvers = crate::application::workload_identity_service::RegistryApprovers {
        managers: h.team_managers.clone(),
    };
    assert!(!approvers.may_answer(&team, "manager-1").await);
    h.team_managers.set(&team, "manager-1");
    assert!(approvers.may_answer(&team, "manager-1").await);
    assert!(!approvers.may_answer(&team, "member-1").await);
    // A personal workspace: its person, and no one else.
    assert!(approvers.may_answer(&h.tenant, USER).await);
    assert!(!approvers.may_answer(&h.tenant, "user-2").await);
}

/// A gated call inside a run a workload started (an agent state of its
/// workflow, here) is held with the workload's card, and no standing allow,
/// the run's subject's or its person's, passes it.
#[tokio::test]
async fn a_gated_call_in_a_workload_started_run_is_held_with_its_card() {
    let h = harness().await;
    let workload = harness_workload();
    let sub = workload.subject(&h.tenant);
    for user in [USER, sub.as_str()] {
        h.standing_allow(user, "aegis.task.execute", None).await;
    }
    let held = pending_id(
        h.call_as(h.workload_execution, "aegis.task.execute", h.args("b-1"))
            .await,
    );
    let row = h.rows().await.into_iter().find(|r| r.id == held).unwrap();
    assert_eq!(row.workload_initiator.as_ref(), Some(&workload));
    assert_eq!(row.user_sub, sub);
    assert!(h.started().is_empty(), "nothing ran before its answer");

    // The person path is unchanged: the same allow passes `USER`'s run.
    let value = direct(
        h.call_as(h.execution, "aegis.task.execute", h.args("b-1"))
            .await,
    );
    assert_ne!(value["status"], "approval_pending", "{value}");
}
