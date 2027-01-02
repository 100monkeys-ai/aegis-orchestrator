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
                    env_var_denylist: None,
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

    /// An "always allow" of `tool` for `user_sub`, on the binding its call
    /// names or on none, in `profile` or in none.
    async fn standing_allow(
        &self,
        user_sub: &str,
        tool: &str,
        binding: Option<&str>,
        profile: Option<uuid::Uuid>,
    ) {
        self.repo
            .insert_policy(&ToolApprovalPolicy {
                id: ToolApprovalPolicyId::new(),
                tenant_id: self.tenant.clone(),
                user_sub: user_sub.to_string(),
                tool_name: tool.to_string(),
                binding_id: binding.map(str::to_string),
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

/// A host state's arguments: its name. The call acts through no binding.
fn state_args() -> Value {
    json!({ "name": "web" })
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
        h.standing_allow(user, APPLY, None, Some(w.profile)).await;
        h.standing_allow(user, APPLY, None, None).await;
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
    // Past the gate the apply itself answers: this harness has no host states.
    let answer = h
        .route_tool(&keyed, APPLY, state_args(), None)
        .await
        .expect("the key's call answers");
    assert_eq!(
        answer["error"], "Host state is not available on this node.",
        "the key's call did not reach the apply: {answer}"
    );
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
    let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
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

/// What a node reads of a team's status, as a test sets it. A workload has
/// no membership to read.
struct Colony(Option<crate::application::request_context_cache::TeamSessionRefusal>);

#[async_trait]
impl crate::application::request_context_cache::TeamSessionAccess for Colony {
    async fn session_refusal(
        &self,
        _: &str,
        _: &TenantId,
    ) -> Option<crate::application::request_context_cache::TeamSessionRefusal> {
        panic!("a workload's session had a membership read")
    }

    async fn status_refusal(
        &self,
        _: &TenantId,
    ) -> Option<crate::application::request_context_cache::TeamSessionRefusal> {
        self.0
    }
}

/// A workload of a team's workspace (ADR-111): its session's call is
/// refused 402 `COLONY_SUSPENDED` while the colony is suspended, and goes
/// on while the team is active.
#[tokio::test]
async fn a_workloads_call_in_a_suspended_colony_is_refused_402() {
    use crate::application::request_context_cache::TeamSessionRefusal;
    for (status, refused) in [(Some(TeamSessionRefusal::Suspended), true), (None, false)] {
        let mut h = harness().await;
        h.tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let (h, w) = on_workload(h, &[PLAN]).await;
        h.service.set_team_session_access(Arc::new(Colony(status)));
        let token = h.workload_session(&w).await;

        let answer = h.route_tool(&token, PLAN, state_args(), None).await;
        assert!(!withdrawn(&answer), "{answer:?}");
        let refusal = answer.as_ref().err().map(|e| e.refusal());
        let suspended = refusal
            .as_ref()
            .is_some_and(|r| (r.http_status, r.code) == (402, "COLONY_SUSPENDED"));
        assert_eq!(suspended, refused, "{answer:?}");
    }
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
        h.standing_allow(user, "aegis.task.execute", Some("b-1"), None)
            .await;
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

// ============================================================================
// The chain a CI pipeline runs to start a workflow (AEGIS ADR-164 W3, W5, W6;
// ADR-167 D1, D7): its OIDC token exchanged for a machine token, the machine
// token attested as a SEAL session, then `aegis.workflow.run` sent as an
// envelope that session's key signed. The run acts as the workload, records
// it, and keeps the envelope that started it.
// ============================================================================

const CHAIN_ORIGIN: &str = "https://api.test.example";
const CHAIN_JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
const CHAIN_WORKFLOW: &str = "deploy-docs";
const CHAIN_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// Temporal, accepting every start.
struct AcceptingEngine;

#[async_trait]
impl crate::application::ports::WorkflowEnginePort for AcceptingEngine {
    async fn register_workflow(
        &self,
        _: &crate::application::temporal_mapper::TemporalWorkflowDefinition,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(
        &self,
        _: crate::application::ports::StartWorkflowParams<'_>,
    ) -> anyhow::Result<String> {
        Ok("temporal-run-1".to_string())
    }
}

/// A registered workflow of two system states, named [`CHAIN_WORKFLOW`].
fn chain_workflow() -> crate::domain::workflow::Workflow {
    use crate::domain::workflow::{
        StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowMetadata,
        WorkflowSpec, WorkflowState,
    };
    use std::collections::HashMap;
    let state = |command: &str, transitions: Vec<TransitionRule>| WorkflowState {
        kind: StateKind::System {
            command: command.to_string(),
            env: HashMap::new(),
            workdir: None,
        },
        transitions,
        timeout: None,
        max_state_visits: None,
        outcome: Default::default(),
        needs: Vec::new(),
        concurrency: None,
        services: Vec::new(),
        cache: None,
        artifacts: None,
        environment: None,
    };
    let mut states = HashMap::new();
    states.insert(
        StateName::new("START").unwrap(),
        state(
            "echo ready",
            vec![TransitionRule {
                condition: TransitionCondition::Always,
                target: StateName::new("END").unwrap(),
                feedback: None,
            }],
        ),
    );
    states.insert(StateName::new("END").unwrap(), state("echo done", vec![]));
    Workflow::new(
        WorkflowMetadata {
            name: CHAIN_WORKFLOW.to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("START").unwrap(),
            context: HashMap::new(),
            states,
            storage: Default::default(),
            max_total_transitions: None,
            timeout: None,
            default_schedule: None,
            repositories: None,
            profile: None,
            approvals: Vec::new(),
            network: None,
            concurrency: None,
            carbon_forge: None,
        },
    )
    .unwrap()
}

/// The claims segment of a JWT.
fn jwt_claims(token: &str) -> Value {
    use base64::Engine;
    serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap()
}

/// A pipeline's GitHub OIDC token is exchanged for a machine token, which
/// attests a SEAL session under its binding's context; the session's signed
/// envelope calls `aegis.workflow.run`. The run is started as the workload
/// (its subject and kind), records the workload (binding, issuer, commit),
/// and keeps the envelope that started it: the session's id, which the
/// session's `identity.session_attested` row names beside the machine
/// token's `jti`, and the envelope's digest.
#[tokio::test]
async fn a_pipelines_sealed_workflow_run_records_its_workload_and_its_envelope() {
    use crate::application::attestation_service::AttestationServiceImpl;
    use crate::application::start_workflow_execution::StandardStartWorkflowExecutionUseCase;
    use crate::application::workload_attest::WorkloadAttestor;
    use crate::application::workload_identity_exchange::tests::{
        rsa_jwk, FakeIssuers, FakeTransit, RSA_PEM,
    };
    use crate::application::workload_identity_exchange::{
        MachineTokenVerifier, TokenExchangeService,
    };
    use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
    use crate::domain::seal_session::SealStartAttestation;
    use crate::domain::secrets::SecretStore;
    use crate::domain::security_context::repository::SecurityContextRepository;
    use crate::domain::workload_identity_exchange::{
        machine_subject, InMemorySubjectJtiStore, InMemoryWorkloadAuditLog,
        GRANT_TYPE_TOKEN_EXCHANGE, TOKEN_TYPE_JWT,
    };
    use crate::infrastructure::rate_limit::exchange_limits::ExchangeRateLimits;
    use crate::infrastructure::repositories::{
        InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
    };
    use crate::infrastructure::seal::attestation::AttestationService;
    use crate::infrastructure::seal::envelope::{canonical_message, SealEnvelope};
    use crate::infrastructure::seal::signature::SecurityTokenIssuer;
    use crate::infrastructure::workload_identity_jwks::IssuerKeyCache;
    use base64::Engine;
    use ed25519_dalek::Signer;
    use sha2::{Digest, Sha256};

    let mut h = harness().await;
    let tenant = h.tenant.clone();
    // A context of the workspace's own, as `/v1/seal/attest` admits one.
    let context = format!("tenant-{}-pipelines", tenant.as_str());

    // The workspace trusts GitHub's issuer and binds the repository to a
    // profile listing `aegis.workflow.run`, under the context its sessions
    // attest.
    h.service = h
        .service
        .with_profiles(Arc::new(RepoProfiles(h.identity_profiles.clone())));
    let now = chrono::Utc::now();
    let profile = Profile {
        id: ProfileId::new(),
        tenant_id: tenant.clone(),
        user_sub: USER.to_string(),
        name: "pipelines".to_string(),
        bindings: vec![],
        tools: ToolAllowList(vec![ToolPattern::parse("aegis.workflow.run").unwrap()]),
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
            &tenant,
            &IssuerSpec {
                name: "github".into(),
                issuer: GITHUB_ACTIONS_ISSUER.into(),
                jwks_url: CHAIN_JWKS.into(),
                kind: IssuerKind::Github,
                audience: tenant_audience(CHAIN_ORIGIN, &tenant),
                algorithms: vec!["RS256".into()],
                max_token_lifetime_seconds: 3600,
                run_url_template: Some(
                    "https://github.com/{repository}/actions/runs/{run_id}".into(),
                ),
                status: RegistryStatus::Active,
            },
            USER,
        )
        .await
        .unwrap()
        .after
        .unwrap();
    let spec: BindingSpec = serde_json::from_value(json!({
        "name": "docs-pipeline",
        "claim_matches": {
            "repository_id": "123",
            "repository_owner_id": "456",
            "ref": "refs/heads/main",
        },
        "profile": profile.id.0,
        "security_context": context,
        "vault_paths": [],
    }))
    .unwrap();
    let binding = h
        .identity_repo
        .put_binding(&tenant, issuer.id, &spec, USER)
        .await
        .unwrap()
        .after
        .unwrap();

    // The workspace's registered workflow, and the start the tool calls.
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows
        .save_for_tenant(&tenant, &chain_workflow())
        .await
        .unwrap();
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let engine: Arc<dyn crate::application::ports::WorkflowEnginePort> = Arc::new(AcceptingEngine);
    let start = StandardStartWorkflowExecutionUseCase::new(
        workflows,
        runs.clone(),
        Arc::new(tokio::sync::RwLock::new(Some(engine))),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(32)),
    );
    // The run carries the binding's profile, read from the registry as the
    // node wires it at startup.
    start.set_profiles(Arc::new(RepoProfiles(h.identity_profiles.clone())));
    // A run no person started takes its tenant's own tier context (AEGIS
    // ADR-169 D2): this tenant's, as the node reads it.
    start.set_run_contexts(Arc::new(TeamTier));
    h.service = h.service.with_workflow_execution(Arc::new(start));

    // 1. The exchange (W3): the pipeline's OIDC token for a machine token.
    let issuers = Arc::new(FakeIssuers::default());
    issuers
        .docs
        .lock()
        .insert(CHAIN_JWKS.into(), json!({ "keys": [rsa_jwk("gh-1")] }));
    let transit: Arc<dyn SecretStore> = Arc::new(FakeTransit);
    let audit = Arc::new(InMemoryWorkloadAuditLog::new());
    let exchange = TokenExchangeService::new(
        h.identity_repo.clone(),
        Arc::new(IssuerKeyCache::new(issuers)),
        Arc::new(InMemorySubjectJtiStore::new()),
        audit.clone(),
        transit.clone(),
        CHAIN_ORIGIN.to_string(),
        Arc::new(ExchangeRateLimits::new()),
    );
    let at = chrono::Utc::now().timestamp();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("gh-1".to_string());
    let oidc = jsonwebtoken::encode(
        &header,
        &json!({
            "iss": GITHUB_ACTIONS_ISSUER,
            "aud": tenant_audience(CHAIN_ORIGIN, &tenant),
            "sub": "repo:acme/docs:ref:refs/heads/main",
            "repository": "acme/docs",
            "repository_id": "123",
            "repository_owner": "acme",
            "repository_owner_id": "456",
            "ref": "refs/heads/main",
            "workflow_ref": "acme/docs/.github/workflows/publish.yml@refs/heads/main",
            "sha": CHAIN_SHA,
            "run_id": "987",
            "event_name": "push",
            "iat": at,
            "nbf": at,
            "exp": at + 300,
            "jti": uuid::Uuid::new_v4().to_string(),
        }),
        &jsonwebtoken::EncodingKey::from_rsa_pem(RSA_PEM.as_bytes()).unwrap(),
    )
    .unwrap();
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", GRANT_TYPE_TOKEN_EXCHANGE)
        .append_pair("subject_token", &oidc)
        .append_pair("subject_token_type", TOKEN_TYPE_JWT)
        .append_pair("audience", tenant.as_str());
    let grant = exchange
        .exchange(
            Some("application/x-www-form-urlencoded"),
            form.finish().as_bytes(),
            "198.51.100.7".parse().unwrap(),
        )
        .await
        .map_err(|refused| refused.description)
        .expect("the pipeline's token is exchanged");
    let machine_token = grant.access_token.expose().to_string();

    // 2. The attestation (W6; ADR-167 D7): the machine token becomes a SEAL
    // session for the key the pipeline holds, under the binding's context.
    let attestor = WorkloadAttestor::new(
        Arc::new(MachineTokenVerifier::new(
            transit,
            CHAIN_ORIGIN.to_string(),
            h.identity_repo.clone(),
        )),
        Arc::new(
            crate::application::workload_session::RegistryWorkloadSessions::new(
                h.identity_repo.clone(),
                h.identity_profiles.clone(),
            ),
        ),
        audit.clone(),
    );
    let Ok(admitted) = attestor.admit(&machine_token).await else {
        panic!("the machine token is not admitted");
    };
    let contexts =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let mut session_context = super::approval_gate_tests::security_context("aegis.*");
    session_context.name = context.clone();
    contexts.save(session_context).await.unwrap();
    let attestation = AttestationServiceImpl::new(
        contexts,
        h.sessions.clone(),
        Arc::new(
            SecurityTokenIssuer::new(RSA_PEM, "aegis-orchestrator", &Default::default()).unwrap(),
        ),
    );
    let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    let attested = attestation
        .attest_with_escalation(
            admitted.attestation_request(
                base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()),
                None,
                None,
            ),
            None,
        )
        .await
        .expect("the workload's session is attested");
    let session_id = attested
        .session_id
        .clone()
        .expect("the attestation answers the session's id");
    attestor
        .record(&admitted, Some(session_id.as_str()))
        .await
        .expect("the session's audit row is written");
    let security_token = attested.security_token.expose().to_string();

    // 3. The call (W6; ADR-167 D1): `aegis.workflow.run` as an envelope the
    // session's key signed, through what `/v1/seal/invoke` calls.
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "aegis.workflow.run",
            "arguments": { "name": CHAIN_WORKFLOW, "input": { "revision": "r-42" } },
        },
    });
    let signed_at = chrono::Utc::now();
    let signature = base64::engine::general_purpose::STANDARD.encode(
        key.sign(&canonical_message(&security_token, &payload, signed_at).unwrap())
            .to_bytes(),
    );
    let envelope = SealEnvelope {
        protocol: "seal/v1".to_string(),
        security_token: security_token.clone().into(),
        signature: signature.clone(),
        payload,
        timestamp: signed_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    };
    let answer = h
        .service
        .invoke_tool(&envelope)
        .await
        .expect("aegis.workflow.run answers");
    let run_id = answer["execution_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the run's execution_id in {answer}"));

    // 4. The run's start record.
    let run = runs
        .find_by_id_for_tenant(&tenant, ExecutionId::from_string(run_id).unwrap())
        .await
        .unwrap()
        .expect("the run is stored");
    let subject = machine_subject(&tenant, issuer.id);
    assert_eq!(run.initiating_user_sub.as_deref(), Some(subject.as_str()));
    assert_eq!(
        run.security_context_name, "zaru-business",
        "a pipeline's run is recorded under its tenant's tier context, never the SEAL context its start names"
    );
    assert!(
        matches!(
            &run.initiating_identity_kind,
            Some(crate::domain::iam::IdentityKind::Workload { binding: b, issuer: i, .. })
                if *b == binding.id && *i == issuer.id
        ),
        "{:?}",
        run.initiating_identity_kind
    );
    let workload = run
        .workload_initiator
        .clone()
        .expect("the run records its workload");
    assert_eq!(workload.binding.id, binding.id);
    assert_eq!(workload.binding.revision, binding.revision);
    assert_eq!(workload.issuer, issuer.id);
    assert_eq!(workload.src["sha"], CHAIN_SHA);
    assert_eq!(
        run.seal_attestation,
        Some(SealStartAttestation {
            session_id: session_id.clone(),
            envelope_digest: hex::encode(Sha256::digest(signature.as_bytes())),
        })
    );

    // The session's id leads to the machine token that attested it.
    let rows = audit.rows();
    let attested_row = rows
        .iter()
        .find(|row| row.after_state["session_id"] == session_id.as_str())
        .expect("the session's identity.session_attested row");
    assert_eq!(
        attested_row.after_state["token_jti"],
        jwt_claims(&machine_token)["jti"]
    );
    assert_eq!(attested_row.after_state["src"]["sha"], CHAIN_SHA);
}

/// A tenant's own tier context, as the node reads it: Business.
struct TeamTier;

#[async_trait::async_trait]
impl crate::application::run_context::TenantRunContexts for TeamTier {
    async fn tenant_context(&self, _: &TenantId) -> Result<String, String> {
        Ok("zaru-business".to_string())
    }
}
