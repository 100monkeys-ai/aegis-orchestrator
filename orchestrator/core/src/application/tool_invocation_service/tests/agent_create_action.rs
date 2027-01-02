// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workflow action `agent_create` (AEGIS ADR-142 A2, its Update of
//! 2026-12-16): a run registers an agent manifest as its own step, as its
//! person and in its own tenant, through `aegis.agent.create`'s path. Driven
//! through a real `ToolInvocationService` and `run_host_action`, as the
//! worker's RunHostAction reaches it.

use super::*;
use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};
use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
use serde_json::json;

const ALICE: &str = "5e6f0000-alice";
const BOB: &str = "7a8b0000-bob";

fn tenant(sub: &str) -> TenantId {
    TenantId::for_consumer_user(sub).unwrap()
}

const MANIFEST: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: "example-skill"
  version: "1.0.0"
  description: "A skill imported for a test"
spec:
  runtime:
    language: "python"
    version: "3.11"
  task:
    instruction: "Answer the question you are given."
"#;

/// Records each agent it is asked to deploy: the tenant and the manifest's
/// name and version.
#[derive(Default)]
struct Deploys(parking_lot::Mutex<Vec<(TenantId, String, String)>>);

#[async_trait]
impl AgentLifecycleService for Deploys {
    async fn deploy_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        _force: bool,
        _scope: crate::domain::agent::AgentScope,
        _caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<AgentId> {
        self.0.lock().push((
            tenant_id.clone(),
            manifest.metadata.name.clone(),
            manifest.metadata.version.clone(),
        ));
        Ok(AgentId::new())
    }

    async fn get_agent_for_tenant(&self, _tenant_id: &TenantId, _id: AgentId) -> Result<Agent> {
        anyhow::bail!("not exercised")
    }

    async fn update_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _id: AgentId,
        _manifest: AgentManifest,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }

    async fn list_agent_versions_by_name(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
    ) -> Result<Vec<Agent>> {
        Ok(vec![])
    }

    async fn change_agent_status(
        &self,
        _tenant_id: &TenantId,
        _id_or_name: &str,
        _version: Option<&str>,
        _status: crate::domain::agent::AgentStatus,
    ) -> Result<crate::domain::repository::StatusChange<Agent>> {
        anyhow::bail!("not exercised")
    }

    async fn list_agents_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }

    async fn lookup_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
    }

    async fn lookup_agent_visible_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
    }

    async fn lookup_agent_for_tenant_with_version(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
        _version: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
    }

    async fn list_agents_visible_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }

    async fn list_versions_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _agent_id: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

struct World {
    service: ToolInvocationService,
    deploys: Arc<Deploys>,
    runs: Arc<InMemoryWorkflowExecutionRepository>,
}

fn world() -> World {
    let agent = test_agent_with_tools(&[]);
    let execution = Execution::new_with_id(
        ExecutionId::new(),
        agent.id,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        "zaru-pro".to_string(),
    );
    let (fsal, volume_registry, _root) = test_fsal_deps();
    let deploys = Arc::new(Deploys::default());
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
        fsal,
        volume_registry,
        deploys.clone(),
        Arc::new(LogsTestExecutionService { execution }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(64)),
        None,
    )
    .with_workflow_execution_repo(runs.clone());
    World {
        service,
        deploys,
        runs,
    }
}

/// A running workflow run of `sub`'s, started by `sub`.
async fn run_of(w: &World, sub: &str) -> uuid::Uuid {
    let id = ExecutionId::new();
    let now = chrono::Utc::now();
    let run = WorkflowExecution {
        key_scopes: None,
        id,
        workflow_id: WorkflowId::new(),
        tenant_id: tenant(sub),
        status: crate::domain::execution::ExecutionStatus::Running,
        current_state: StateName::new("REGISTER").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({}),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: Some(sub.to_string()),
        initiating_identity_kind: None,
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
        workload_initiator: None,
        seal_attestation: None,
        security_context_name: "aegis-system-operator".to_string(),
    };
    w.runs.save_for_tenant(&tenant(sub), &run).await.unwrap();
    id.0
}

fn args(manifest: &str) -> String {
    json!({ "manifest": manifest }).to_string()
}

#[tokio::test]
async fn a_runs_agent_create_registers_the_manifest_in_the_runs_tenant() {
    let w = world();
    let run = run_of(&w, ALICE).await;

    let answer = w
        .service
        .run_host_action(&tenant(ALICE), run, None, "agent_create", &args(MANIFEST))
        .await;

    assert!(answer.ok, "{:?} {}", answer.sentence, answer.result);
    assert_eq!(answer.result["deployed"], true, "{}", answer.result);
    assert_eq!(answer.result["name"], "example-skill", "{}", answer.result);
    assert_eq!(answer.result["version"], "1.0.0", "{}", answer.result);
    assert_eq!(
        *w.deploys.0.lock(),
        vec![(
            tenant(ALICE),
            "example-skill".to_string(),
            "1.0.0".to_string()
        )]
    );
}

#[tokio::test]
async fn another_tenants_run_registers_nothing() {
    let w = world();
    let run = run_of(&w, ALICE).await;

    let answer = w
        .service
        .run_host_action(&tenant(BOB), run, None, "agent_create", &args(MANIFEST))
        .await;

    assert!(!answer.ok, "{}", answer.result);
    assert!(w.deploys.0.lock().is_empty());
}

#[tokio::test]
async fn a_manifest_that_is_not_an_agent_fails_the_step_with_its_reason() {
    let w = world();
    let run = run_of(&w, ALICE).await;

    let answer = w
        .service
        .run_host_action(
            &tenant(ALICE),
            run,
            None,
            "agent_create",
            &args("kind: Agent\nmetadata: {}\n"),
        )
        .await;

    assert!(!answer.ok, "{}", answer.result);
    let sentence = answer.sentence.unwrap_or_default();
    assert!(
        sentence.contains("Agent manifest parse/validation failed"),
        "{sentence}"
    );
    assert!(w.deploys.0.lock().is_empty());
}

#[tokio::test]
async fn agent_create_needs_its_manifest() {
    let w = world();
    let run = run_of(&w, ALICE).await;

    let answer = w
        .service
        .run_host_action(&tenant(ALICE), run, None, "agent_create", "{}")
        .await;

    assert!(!answer.ok);
    assert_eq!(answer.sentence.as_deref(), Some("`manifest` is required"));
    assert!(w.deploys.0.lock().is_empty());
}

/// zaru ITEM-1690: an `http_check` runs only as a step of the caller's
/// tenant's own run; another tenant's run is refused before any request.
#[tokio::test]
async fn another_tenants_run_checks_no_url() {
    let w = world();
    let run = run_of(&w, ALICE).await;

    let answer = w
        .service
        .run_host_action(
            &tenant(BOB),
            run,
            None,
            "http_check",
            &json!({ "url": "https://127.0.0.1:1/", "attempts": 1 }).to_string(),
        )
        .await;

    assert!(!answer.ok, "{}", answer.result);
    assert_eq!(
        answer.sentence.as_deref(),
        Some(format!("no workflow run {run}").as_str())
    );
}
