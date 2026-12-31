// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an agent of a run may do with the workspace's states and hosts, by
//! where the run's files come from (Carbon Forge ADR-0217 D2.4 and its Update
//! of 2026-12-23, ADR-0229 D1.3).

use super::super::super::approval_gate_tests::{harness_workload, security_context};
use super::*;
use crate::application::file_operations_service::FileOperationsService;
use crate::application::nfs_gateway::VolumeRegistration;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::domain::execution::STARTED_FROM_INPUT_KEY;
use crate::domain::repository::VolumeRepository;
use crate::domain::tool_approval::{RequestPage, ToolApprovalDecision, ToolApprovalRequest};
use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership};
use crate::infrastructure::repositories::{InMemoryAgentRepository, InMemoryExecutionRepository};

mod held_runs;

const CONTEXT: &str = "gate-test-context";

const PLAIN: &str = "  resources:\n    - { id: motd, kind: file, path: /etc/motd, content: hi }\n";

const WITH_A_SECRET: &str = r#"  resources:
    - { id: conf, kind: file, path: /etc/conf, content: "((secret.token))" }
  secrets: { token: "web#token" }
"#;

/// An agent of a run of ALICE's. The workspace holds the host states `motd`,
/// which names no secret, and `conf`, which names one.
struct AnAgent {
    w: World,
    gate: Arc<ToolApprovalService>,
    host: NodeId,
    execution: Execution,
    run: WorkflowExecution,
}

/// An agent of a run whose stored input is `input` and whose token said `src`.
async fn agent_of(input: Value, src: Value) -> AnAgent {
    let gate = approvals();
    let mut w = world_with(None, Some(gate.clone()));
    let host = edge(&tenant(ALICE), &[]);
    w.edges.upsert(&host).await.unwrap();
    let fields = [("token".to_string(), "Mk9-token-value".to_string())].into();
    w.host_states
        .put_secret(&tenant(ALICE), "web", fields)
        .await
        .unwrap();
    for (name, rest) in [("motd", PLAIN), ("conf", WITH_A_SECRET)] {
        let yaml = manifest(name, host.node_id, rest);
        w.host_states
            .register(&tenant(ALICE), &yaml, ALICE)
            .await
            .unwrap();
    }
    let id = ExecutionId(run_with_input(&w, ALICE, input).await);
    let mut run = w
        .runs
        .find_by_id_for_tenant(&tenant(ALICE), id)
        .await
        .unwrap()
        .unwrap();
    run.workload_initiator = Some(workload(src));
    w.runs.save_for_tenant(&tenant(ALICE), &run).await.unwrap();
    let agent = test_agent_with_tools(&[]);
    let mut execution = Execution::new_with_id(
        ExecutionId::new(),
        agent.id,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: Some(id.0),
            attachments: Vec::new(),
        },
        5,
        CONTEXT.to_string(),
    );
    execution.tenant_id = tenant(ALICE);
    execution.initiating_user_sub = Some(ALICE.to_string());
    let contexts =
        crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
    contexts.save(security_context("aegis.*")).await.unwrap();
    w.service.security_context_repo = Arc::new(contexts);
    w.service.agent_lifecycle = Arc::new(FilteringAgentLifecycleService { agent, owner: None });
    w.service.execution_service = Arc::new(LogsTestExecutionService {
        execution: execution.clone(),
    });
    AnAgent {
        w,
        gate,
        host: host.node_id,
        execution,
        run,
    }
}

fn manifest(name: &str, host: NodeId, rest: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: {name} }}\nspec:\n  \
         target: {{ Node: {host} }}\n{rest}"
    )
}

fn workload(src: Value) -> crate::domain::workload_identity_exchange::WorkloadInitiator {
    let mut workload = harness_workload();
    workload.src = src;
    workload
}

fn on_a_lane() -> Value {
    json!({ "carbon_pipeline": { "tree": "app", "lane": "feat/x" } })
}

impl AnAgent {
    /// The agent as one that an agent of the run started: it is in no run
    /// itself and has the run's workload.
    fn in_no_run(mut self) -> Self {
        self.execution.input.workflow_execution_id = None;
        self.execution.workload_initiator = self.run.workload_initiator.clone();
        self.w.service.execution_service = Arc::new(LogsTestExecutionService {
            execution: self.execution.clone(),
        });
        self
    }

    /// The agent as one a person's own run, or an agent of it, started: it is
    /// in no run, acts for no workload and was started from what `mark` says.
    fn started_from(mut self, mark: Value) -> Self {
        self.execution.input.workflow_execution_id = None;
        self.execution.input.input = json!({ STARTED_FROM_INPUT_KEY: mark });
        self.w.service.execution_service = Arc::new(LogsTestExecutionService {
            execution: self.execution.clone(),
        });
        self
    }

    /// The agent as one of a run that acts for nobody.
    fn for_no_person(mut self) -> Self {
        self.execution.initiating_user_sub = None;
        self.w.service.execution_service = Arc::new(LogsTestExecutionService {
            execution: self.execution.clone(),
        });
        self
    }

    /// What the agent's call of `tool` answers: the refusal's text as `Err`.
    async fn calls(&self, tool: &str, args: Value) -> Result<Value, String> {
        let answer = self
            .w
            .service
            .invoke_tool_internal(
                &self.execution.agent_id,
                self.execution.id,
                tenant(ALICE),
                1,
                Vec::new(),
                tool.to_string(),
                args,
            )
            .await;
        match answer {
            Ok(ToolInvocationResult::Direct(v)) => Ok(v),
            Ok(other) => panic!("{tool} answered {other:?}"),
            Err(e) => Err(e.to_string()),
        }
    }

    /// What a step of the agent's run is answered for `action`.
    async fn step(
        &self,
        action: &str,
        args: Value,
    ) -> super::super::super::host_states::HostActionAnswer {
        self.w
            .service
            .run_host_action(
                &tenant(ALICE),
                self.run.id.0,
                None,
                action,
                &args.to_string(),
            )
            .await
    }

    async fn is_refused(&self, tool: &str, args: Value) -> bool {
        let refused = format!("{tool} is refused: ");
        match self.calls(tool, args).await {
            Ok(_) => false,
            Err(e) => e.contains(&refused),
        }
    }

    async fn cards(&self) -> Vec<ToolApprovalRequest> {
        self.gate.list_all(None, RequestPage::ALL).await.unwrap()
    }
}

/// The files an agent's tools open: a volume that ALICE keeps, and the
/// agent's own at `/workspace`. Each holds `notes.txt`, which says `first`.
struct Files {
    dir: tempfile::TempDir,
    kept: VolumeId,
    own: VolumeId,
}

impl Files {
    fn notes_in(&self, volume: VolumeId) -> String {
        let path = self.dir.path().join(format!("hosts/{volume}/notes.txt"));
        std::fs::read_to_string(path).unwrap()
    }
}

impl AnAgent {
    /// Give the agent's tools their files, and its context the tools of the
    /// `fs` family.
    async fn with_files(&mut self) -> Files {
        let dir = tempfile::tempdir().unwrap();
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        let mut ids = Vec::new();
        for (class, owner) in [
            (
                StorageClass::persistent(),
                VolumeOwnership::persistent(ALICE),
            ),
            (
                StorageClass::ephemeral_hours(1),
                VolumeOwnership::execution(self.execution.id),
            ),
        ] {
            let mut volume = Volume::new(
                "files".to_string(),
                tenant(ALICE),
                class,
                VolumeBackend::HostPath {
                    path: std::path::PathBuf::from("/placeholder"),
                },
                1024 * 1024,
                owner,
            )
            .unwrap();
            volume.backend = VolumeBackend::HostPath {
                path: std::path::PathBuf::from(format!("/hosts/{}", volume.id)),
            };
            volume.mark_available().unwrap();
            volumes.save(&volume).await.unwrap();
            let root = dir.path().join(format!("hosts/{}", volume.id));
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("notes.txt"), "first").unwrap();
            ids.push(volume.id);
        }
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
            volumes as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoOpEventPublisher),
        ));
        let service = &mut self.w.service;
        service.file_operations_service = Some(Arc::new(FileOperationsService::new(
            fsal.clone(),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(InMemoryAgentRepository::new()),
        )));
        service.fsal = fsal;
        service.volume_registry.register(VolumeRegistration {
            volume_id: ids[1],
            execution_id: self.execution.id,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: crate::domain::fsal::FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: vec!["/**".to_string()],
            },
            mount_point: std::path::PathBuf::from("/workspace"),
            remote_path: String::new(),
        });
        let mut context = security_context("aegis.*");
        context
            .capabilities
            .extend(security_context("fs.*").capabilities);
        let contexts =
            crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
        contexts.save(context).await.unwrap();
        service.security_context_repo = Arc::new(contexts);
        Files {
            dir,
            kept: ids[0],
            own: ids[1],
        }
    }
}

/// An agent of a proposed run, or of a shadow run, opens no volume that its
/// person keeps, and is told the same of one that does not exist. The files of
/// its run stay its own to read and write.
#[tokio::test]
async fn an_agent_of_a_proposed_or_a_shadow_run_opens_only_its_runs_files() {
    let proposed = json!({ "carbon_pipeline": { "proposed": true } });
    let shadow = json!({
        "run_event": "content.landed",
        "run_on": "trunk",
        "deploy_environment": false,
    });
    for (input, src) in [(proposed, pipeline_on("trunk")), (json!({}), shadow)] {
        let case = format!("{input} {src}");
        let mut agent = agent_of(input, src).await;
        let files = agent.with_files().await;
        let kept = files.kept.to_string();
        let notes = json!({ "volume_id": kept, "path": "/notes.txt" });
        for (tool, args) in [
            (
                "aegis.file.write",
                json!({ "volume_id": kept, "path": "/notes.txt", "content": "second" }),
            ),
            ("aegis.file.read", notes.clone()),
            ("aegis.file.list", json!({ "volume_id": kept, "path": "/" })),
            (
                "aegis.file.mkdir",
                json!({ "volume_id": kept, "path": "/new" }),
            ),
            ("aegis.file.delete", notes.clone()),
            ("aegis.volume.list", json!({})),
            ("aegis.volume.quota", json!({})),
            (
                "aegis.volume.create",
                json!({ "label": "new", "size_limit_bytes": 1024 }),
            ),
            ("aegis.volume.delete", json!({ "volume_id": kept })),
            ("aegis.attachment.read", notes.clone()),
            ("aegis.execution.file", notes.clone()),
        ] {
            assert!(agent.is_refused(tool, args).await, "{case} {tool}");
        }
        assert_eq!(files.notes_in(files.kept), "first", "{case}");

        let tool = "aegis.execution.file";
        let unknown = json!({ "volume_id": VolumeId::new().to_string(), "path": "/notes.txt" });
        assert_eq!(
            agent.calls(tool, unknown).await.unwrap_err(),
            agent.calls(tool, notes).await.unwrap_err(),
            "{case}"
        );

        let own = json!({ "volume_id": files.own.to_string(), "path": "/notes.txt" });
        let read = agent.calls(tool, own).await.unwrap();
        assert_eq!(read["content"], "first", "{case}: {read}");
        let args = json!({ "path": "/workspace/notes.txt", "content": "second" });
        agent.calls("fs.write", args).await.unwrap();
        assert_eq!(files.notes_in(files.own), "second", "{case}");
    }
}

/// An agent of a run of the trunk's pipeline, on the trunk or on a lane,
/// writes to a volume that its person keeps.
#[tokio::test]
async fn an_agent_of_a_run_of_the_trunks_pipeline_writes_its_persons_files() {
    for input in [json!({}), on_a_lane()] {
        let case = input.to_string();
        let mut agent = agent_of(input, pipeline_on("trunk")).await;
        let files = agent.with_files().await;
        let args = json!({
            "volume_id": files.kept.to_string(),
            "path": "/notes.txt",
            "content": "second",
        });
        let written = agent.calls("aegis.file.write", args).await.unwrap();
        assert_eq!(written["success"], true, "{case}: {written}");
        assert_eq!(files.notes_in(files.kept), "second", "{case}");
    }
}

/// An agent of a run that acts for nobody is refused every volume and file
/// tool with that reason, and nothing changes.
#[tokio::test]
async fn an_agent_of_a_run_for_no_person_has_no_volumes_and_no_files() {
    let agent = agent_of(json!({}), pipeline_on("trunk")).await;
    let mut agent = agent.for_no_person();
    let files = agent.with_files().await;
    let kept = files.kept.to_string();
    let notes = json!({ "volume_id": kept, "path": "/notes.txt" });
    for (tool, args) in [
        (
            "aegis.file.write",
            json!({ "volume_id": kept, "path": "/notes.txt", "content": "second" }),
        ),
        ("aegis.file.read", notes.clone()),
        ("aegis.file.list", json!({ "volume_id": kept, "path": "/" })),
        (
            "aegis.file.mkdir",
            json!({ "volume_id": kept, "path": "/new" }),
        ),
        ("aegis.file.delete", notes),
        ("aegis.volume.list", json!({})),
        ("aegis.volume.quota", json!({})),
        (
            "aegis.volume.create",
            json!({ "label": "new", "size_limit_bytes": 1024 }),
        ),
        ("aegis.volume.delete", json!({ "volume_id": kept })),
    ] {
        let refused = agent.calls(tool, args).await.unwrap_err();
        assert!(refused.contains("acts for no person"), "{tool}: {refused}");
    }
    assert_eq!(files.notes_in(files.kept), "first");
}

/// One that was started from a proposed or a shadow run opens none either.
#[tokio::test]
async fn an_agent_started_from_such_a_run_opens_no_volume_its_person_keeps() {
    let person = json!({ "run_event": "manual", "run_on": "trunk" });
    for held_as in ["proposed", "shadow"] {
        let agent = agent_of(json!({}), person.clone()).await;
        let mut agent = agent.started_from(json!({ "as": held_as }));
        let files = agent.with_files().await;
        let args = json!({
            "volume_id": files.kept.to_string(),
            "path": "/notes.txt",
            "content": "second",
        });
        assert!(
            agent.is_refused("aegis.file.write", args).await,
            "{held_as}"
        );
        assert_eq!(files.notes_in(files.kept), "first", "{held_as}");
    }
}

/// An agent of a proposed run, or of a shadow run, changes no state and no
/// host, and nobody is asked about it. It still reads.
#[tokio::test]
async fn an_agent_of_a_proposed_or_a_shadow_run_changes_no_state_and_no_host() {
    let proposed = json!({ "carbon_pipeline": { "proposed": true } });
    let shadow = json!({
        "run_event": "content.landed",
        "run_on": "trunk",
        "deploy_environment": false,
    });
    for (input, src) in [(proposed, pipeline_on("trunk")), (json!({}), shadow)] {
        let case = format!("{input} {src}");
        let agent = agent_of(input, src).await;
        for tool in [
            "aegis.host_state.create",
            "aegis.host_state.update",
            "aegis.host_state.plan",
            "aegis.host_state.apply",
            "aegis.host_state.archive",
            "aegis.provider_state.create",
            "aegis.provider_state.apply",
            "aegis.provider_state.provider.put",
            "aegis.edge.fleet.invoke",
            "aegis.edge.daemon.release",
            "aegis.edge.spoke.bootstrap",
            "aegis.edge.host.revoke",
        ] {
            let args = json!({ "name": "motd" });
            assert!(agent.is_refused(tool, args).await, "{case} {tool}");
        }
        for (tool, args) in [
            ("aegis.host_state.list", json!({})),
            ("aegis.host_state.get", json!({ "name": "motd" })),
        ] {
            assert!(agent.calls(tool, args).await.is_ok(), "{case} {tool}");
        }
        assert!(agent.cards().await.is_empty(), "{case}");
    }
}

/// An agent of a run on a lane plans and applies no host state that names a
/// secret. One that names none is planned, and its apply waits at the gate.
#[tokio::test]
async fn an_agent_of_a_run_on_a_lane_uses_no_state_that_names_a_secret() {
    for (input, src) in [
        (on_a_lane(), pipeline_on("trunk")),
        (json!({}), pipeline_on("lane")),
        (json!({}), json!({ "run_event": "manual" })),
    ] {
        let case = format!("{input} {src}");
        let agent = agent_of(input, src).await;
        for tool in ["aegis.host_state.plan", "aegis.host_state.apply"] {
            let args = json!({ "name": "conf" });
            assert!(agent.is_refused(tool, args).await, "{case} {tool}");
        }
        assert!(agent.cards().await.is_empty(), "{case}");

        let args = json!({ "name": "motd" });
        let plan = "aegis.host_state.plan";
        assert!(!agent.is_refused(plan, args.clone()).await, "{case}");
        let asked = agent.calls("aegis.host_state.apply", args).await.unwrap();
        assert_eq!(asked["status"], "approval_pending", "{case}: {asked}");
    }
}

/// An agent of a run on the trunk is asked about as before.
#[tokio::test]
async fn an_agent_of_a_run_on_the_trunk_waits_at_the_gate() {
    let agent = agent_of(json!({}), pipeline_on("trunk")).await;
    let args = json!({ "name": "conf" });
    let asked = agent.calls("aegis.host_state.apply", args).await.unwrap();
    assert_eq!(asked["status"], "approval_pending", "{asked}");
}

/// An agent in no run is held by the workload it acts for: one of a lane's run
/// uses no state that names a secret.
#[tokio::test]
async fn an_agent_in_no_run_is_held_by_the_lane_of_its_workload() {
    let agent = agent_of(json!({}), pipeline_on("lane")).await.in_no_run();
    for tool in ["aegis.host_state.plan", "aegis.host_state.apply"] {
        let args = json!({ "name": "conf" });
        assert!(agent.is_refused(tool, args).await, "{tool}");
    }
    assert!(agent.cards().await.is_empty());

    let args = json!({ "name": "motd" });
    let asked = agent.calls("aegis.host_state.apply", args).await.unwrap();
    assert_eq!(asked["status"], "approval_pending", "{asked}");
    let card = agent.cards().await.remove(0);
    assert_eq!(
        card.arguments["asked_from"],
        "a run that is not known to run landed files"
    );
}

/// One whose workload runs a lane's own pipeline file, or shadows the old CI,
/// changes no state and no host.
#[tokio::test]
async fn an_agent_in_no_run_of_a_proposed_or_a_shadow_workload_changes_nothing() {
    let mut own_file = pipeline_on("lane");
    own_file["iss"] = json!(crate::domain::workload_identity::CARBON_FORGE_ISSUER);
    own_file["sub"] = json!("carbon-forge:instance:i:workspace:w:tree:app:pipeline:ci");
    own_file["pipeline_from"] = json!("lane");
    let shadow = json!({
        "run_event": "content.landed",
        "run_on": "trunk",
        "deploy_environment": false,
    });
    for src in [own_file, shadow] {
        let case = src.to_string();
        let agent = agent_of(json!({}), src).await.in_no_run();
        for tool in [
            "aegis.host_state.create",
            "aegis.host_state.apply",
            "aegis.provider_state.apply",
            "aegis.edge.fleet.invoke",
        ] {
            let args = json!({ "name": "motd" });
            assert!(agent.is_refused(tool, args).await, "{case} {tool}");
        }
        assert!(agent.cards().await.is_empty(), "{case}");
    }
}

/// An agent that was started from a run on a lane, or from a proposed or a
/// shadow run, is held as that run is. What cannot be read counts as a lane.
#[tokio::test]
async fn an_agent_is_held_as_the_run_it_was_started_from() {
    let person = json!({ "run_event": "manual", "run_on": "trunk" });
    let lane = json!({ "as": "lane", "lane": "feat/x" });
    for mark in [lane, json!({ "as": "other" }), json!(true)] {
        let agent = agent_of(json!({}), person.clone()).await;
        let agent = agent.started_from(mark.clone());
        for tool in ["aegis.host_state.plan", "aegis.host_state.apply"] {
            let args = json!({ "name": "conf" });
            assert!(agent.is_refused(tool, args).await, "{mark} {tool}");
        }
        assert!(agent.cards().await.is_empty(), "{mark}");
        let args = json!({ "name": "motd" });
        agent.calls("aegis.host_state.apply", args).await.unwrap();
        let card = agent.cards().await.remove(0);
        let shown = card.arguments["asked_from"].as_str().unwrap_or_default();
        let named = mark.get("lane").is_some();
        assert_eq!(shown.contains("the lane \"feat/x\""), named, "{shown}");
        assert!(!shown.is_empty(), "{mark}");
    }
    for (held_as, said) in [
        ("proposed", "this run is a proposed change"),
        ("shadow", "this run shadows its tree's old CI"),
    ] {
        let agent = agent_of(json!({}), person.clone()).await;
        let agent = agent.started_from(json!({ "as": held_as }));
        for tool in ["aegis.host_state.create", "aegis.edge.fleet.invoke"] {
            let args = json!({ "name": "motd" });
            assert!(
                agent.is_refused(tool, args.clone()).await,
                "{held_as} {tool}"
            );
            let refused = agent.calls(tool, args).await.unwrap_err();
            assert!(refused.contains(said), "{held_as} {tool}: {refused}");
        }
        assert!(agent.cards().await.is_empty(), "{held_as}");
    }
}

/// One whose workload runs the trunk's files, or is another issuer's, is
/// asked about as before.
#[tokio::test]
async fn an_agent_in_no_run_of_a_workload_on_the_trunk_waits_at_the_gate() {
    for src in [pipeline_on("trunk"), harness_workload().src] {
        let case = src.to_string();
        let agent = agent_of(json!({}), src).await.in_no_run();
        let args = json!({ "name": "conf" });
        let plan = "aegis.host_state.plan";
        assert!(!agent.is_refused(plan, args.clone()).await, "{case}");
        let asked = agent.calls("aegis.host_state.apply", args).await.unwrap();
        assert_eq!(asked["status"], "approval_pending", "{case}: {asked}");
        let card = agent.cards().await.remove(0);
        assert!(card.arguments.get("asked_from").is_none(), "{case}");
    }
}

/// A run whose record is not there could be any run.
#[tokio::test]
async fn an_agent_whose_run_has_no_record_changes_nothing() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    agent.execution.input.workflow_execution_id = Some(uuid::Uuid::new_v4());
    agent.w.service.execution_service = Arc::new(LogsTestExecutionService {
        execution: agent.execution.clone(),
    });
    let args = json!({ "name": "motd" });
    assert!(agent.is_refused("aegis.host_state.apply", args).await);
    assert!(agent.cards().await.is_empty());
}

/// The card of an agent's call says when its run is a lane's, and which, and
/// never what the caller wrote there itself.
#[tokio::test]
async fn the_card_says_which_lane_the_call_comes_from() {
    let named = "the lane \"feat/x\", whose files nobody has reviewed";
    let unnamed = "a run that is not known to run landed files";
    let trees = json!({ "trees": [{ "workspace": "w", "path": "app", "lane": "feat/x" }] });
    for (input, src, said) in [
        (on_a_lane(), pipeline_on("lane"), Some(named)),
        (trees, pipeline_on("trunk"), Some(named)),
        (json!({}), pipeline_on("lane"), Some(unnamed)),
        (json!({}), pipeline_on("trunk"), None),
    ] {
        let case = format!("{input} {src}");
        let agent = agent_of(input, src).await;
        let args = json!({ "name": "motd", "asked_from": "the trunk" });
        agent.calls("aegis.host_state.apply", args).await.unwrap();
        let card = agent.cards().await.remove(0);
        let shown = card.arguments.get("asked_from").and_then(Value::as_str);
        assert_eq!(shown, said, "{case}");
    }
}

/// The claims of a run that follows its lane's own version of the pipeline
/// file.
fn on_its_lanes_own_file() -> Value {
    let mut src = pipeline_on("lane");
    src["iss"] = json!(crate::domain::workload_identity::CARBON_FORGE_ISSUER);
    src["sub"] = json!("carbon-forge:instance:i:workspace:w:tree:app:pipeline:ci");
    src["pipeline_from"] = json!("lane");
    src
}

/// A step that applies a host state is held as the agents of its run are: by
/// the run's token alone, and by the run that started it.
#[tokio::test]
async fn an_apply_step_is_held_as_an_agent_of_its_run_is() {
    let shadow = json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } });
    for (input, src, said) in [
        (
            json!({}),
            on_its_lanes_own_file(),
            "This run is a proposed change",
        ),
        (
            shadow,
            pipeline_on("trunk"),
            "This run shadows its tree's old CI",
        ),
    ] {
        let case = format!("{input} {src}");
        let agent = agent_of(input, src).await;
        let args = json!({ "name": "motd" });
        let refused = agent.step("host_state_apply", args).await;
        assert!(!refused.ok, "{case}");
        let sentence = refused.sentence.unwrap_or_default();
        assert!(sentence.starts_with(said), "{case}: {sentence}");
        assert!(agent.cards().await.is_empty(), "{case}");
    }
}

/// A step of a proposed or a shadow run acts on no host and registers nothing,
/// and nobody is asked about it.
#[tokio::test]
async fn a_step_of_a_proposed_or_a_shadow_run_changes_nothing() {
    let proposed = json!({ "carbon_pipeline": { "proposed": true } });
    let from_a_shadow = json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } });
    let shadow = json!({
        "run_event": "content.landed",
        "run_on": "trunk",
        "deploy_environment": false,
    });
    for (input, src, said) in [
        (
            proposed,
            pipeline_on("trunk"),
            "this run is a proposed change",
        ),
        (
            json!({}),
            on_its_lanes_own_file(),
            "this run is a proposed change",
        ),
        (json!({}), shadow, "this run shadows its tree's old CI"),
        (
            from_a_shadow,
            pipeline_on("trunk"),
            "this run shadows its tree's old CI",
        ),
    ] {
        let case = format!("{input} {src}");
        let agent = agent_of(input, src).await;
        let (guard, seen) = hub(&agent.w, agent.host, installed);
        let target = format!("{{\"Node\":\"{}\"}}", agent.host);
        for (action, args) in [
            (
                "edge_fleet_invoke",
                json!({ "target": target, "tool": "host.facts" }),
            ),
            (
                "edge_daemon_release",
                json!({
                    "target": target,
                    "url": "https://releases.example/aegis-x86_64",
                    "sha256": SHA,
                }),
            ),
            ("host_state_plan", json!({ "name": "motd" })),
            ("agent_create", json!({ "manifest": "kind: Agent" })),
            ("workflow_create", json!({ "request": {} })),
        ] {
            let refused = agent.step(action, args).await;
            assert!(!refused.ok, "{case} {action}");
            let sentence = refused.sentence.unwrap_or_default();
            let expected = format!("{action} is refused: {said}");
            assert!(sentence.starts_with(&expected), "{case}: {sentence}");
        }
        assert!(agent.cards().await.is_empty(), "{case}");
        drop(guard);
        assert!(seen.await.unwrap().is_empty(), "{case}: reached the host");
    }
}

/// A step of a run on a lane plans no host state that names a secret, as an
/// agent of the run plans none.
#[tokio::test]
async fn a_step_of_a_run_on_a_lane_plans_no_state_that_names_a_secret() {
    for (run_on, name, held) in [
        ("lane", "conf", true),
        ("lane", "motd", false),
        ("trunk", "conf", false),
    ] {
        let agent = agent_of(json!({}), pipeline_on(run_on)).await;
        let args = json!({ "name": name });
        let answer = agent.step("host_state_plan", args).await;
        let sentence = answer.sentence.unwrap_or_default();
        assert_eq!(
            sentence.starts_with("This run is not known to run landed files"),
            held,
            "{run_on} {name}: {sentence}"
        );
    }
}

/// Where the run's files come from is asked again when a step that acts on
/// hosts runs on its approval.
#[tokio::test]
async fn an_approved_fleet_step_is_held_as_an_agent_of_its_run_is() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    let (guard, seen) = hub(&agent.w, agent.host, installed);
    let target = format!("{{\"Node\":\"{}\"}}", agent.host);
    let args = json!({ "target": target, "tool": "host.facts" });
    agent.step("edge_fleet_invoke", args).await;
    let card = agent.cards().await.remove(0);
    agent.run.workload_initiator = Some(workload(on_its_lanes_own_file()));
    agent
        .w
        .runs
        .save_for_tenant(&tenant(ALICE), &agent.run)
        .await
        .unwrap();

    let answer = agent
        .w
        .service
        .workflow_host_action_on_approval(&card)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("proposed change"), "{answer}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// The same rule is asked again when the step runs on its approval.
#[tokio::test]
async fn an_approved_apply_step_is_held_as_an_agent_of_its_run_is() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    let (guard, seen) = hub(&agent.w, agent.host, installed);
    let args = json!({ "name": "motd" });
    agent.step("host_state_apply", args).await;
    let card = agent.cards().await.remove(0);
    agent.run.workload_initiator = Some(workload(on_its_lanes_own_file()));
    agent
        .w
        .runs
        .save_for_tenant(&tenant(ALICE), &agent.run)
        .await
        .unwrap();

    let answer = agent
        .w
        .service
        .workflow_host_action_on_approval(&card)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("proposed change"), "{answer}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// The card of a step says when its run is a lane's, and which, as the card
/// of an agent's call does, and never what the step wrote there itself.
#[tokio::test]
async fn the_card_of_a_step_says_which_lane_its_run_is_on() {
    let named = "the lane \"feat/x\", whose files nobody has reviewed";
    let unnamed = "a run that is not known to run landed files";
    let trees = json!({ "trees": [{ "workspace": "w", "path": "app", "lane": "feat/x" }] });
    for (input, src, said) in [
        (on_a_lane(), pipeline_on("lane"), Some(named)),
        (trees, pipeline_on("trunk"), Some(named)),
        (json!({}), pipeline_on("lane"), Some(unnamed)),
        (json!({}), pipeline_on("trunk"), None),
    ] {
        let case = format!("{input} {src}");
        let agent = agent_of(input, src).await;
        let target = format!("{{\"Node\":\"{}\"}}", agent.host);
        for (action, tool, mut args) in [
            (
                "host_state_apply",
                "aegis.host_state.apply",
                json!({ "name": "motd" }),
            ),
            (
                "edge_fleet_invoke",
                "aegis.edge.fleet.invoke",
                json!({ "target": target, "tool": "host.facts" }),
            ),
            (
                "edge_daemon_release",
                "aegis.edge.daemon.release",
                json!({
                    "target": target,
                    "url": "https://releases.example/aegis-x86_64",
                    "sha256": SHA,
                }),
            ),
        ] {
            args["asked_from"] = json!("the trunk");
            let answer = agent.step(action, args).await;
            let cards = agent.cards().await;
            let card = cards
                .iter()
                .find(|card| card.tool_name == tool)
                .unwrap_or_else(|| panic!("{case} {action}: {:?}", answer.sentence));
            let shown = card.arguments.get("asked_from").and_then(Value::as_str);
            assert_eq!(shown, said, "{case} {action}");
        }
    }
}

/// Where the run's files come from is read again when a person says yes.
#[tokio::test]
async fn an_approved_call_reads_its_runs_origin_again() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    let (guard, seen) = hub(&agent.w, agent.host, installed);
    let args = json!({ "name": "conf" });
    agent.calls("aegis.host_state.apply", args).await.unwrap();
    let card = agent.cards().await.remove(0);
    agent.run.workload_initiator = Some(workload(pipeline_on("lane")));
    agent
        .w
        .runs
        .save_for_tenant(&tenant(ALICE), &agent.run)
        .await
        .unwrap();

    agent
        .gate
        .decide(
            card.id,
            &tenant(ALICE),
            ALICE,
            ToolApprovalDecision::Once,
            &agent.w.service,
        )
        .await
        .unwrap();

    let error = agent.cards().await.remove(0).error.unwrap_or_default();
    assert!(
        error.contains("aegis.host_state.apply is refused: "),
        "{error}"
    );
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}
