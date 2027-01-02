// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an agent of a proposed or a shadow run works with: the files of its
//! own run, and nothing its person keeps (Carbon Forge ADR-0217 D2.4,
//! ADR-0229 D1.3).

use super::*;
use crate::application::user_volume_service::CHAT_ATTACHMENTS_VOLUME_NAME;
use crate::domain::execution::ProducedFile;
use crate::domain::repository::ExecutionRepository;

const FILE: &str = "aegis.execution.file";

/// The input and the token of a proposed run, and of a shadow run.
fn held() -> [(Value, Value); 2] {
    let shadow = json!({
        "run_event": "content.landed",
        "run_on": "trunk",
        "deploy_environment": false,
    });
    [
        (
            json!({ "carbon_pipeline": { "proposed": true } }),
            pipeline_on("trunk"),
        ),
        (json!({}), shadow),
    ]
}

/// Serves the executions it holds.
struct Executions(Vec<Execution>);

#[async_trait]
impl ExecutionService for Executions {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        _: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, id: ExecutionId) -> Result<Execution> {
        self.get_execution_unscoped(id).await
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        self.0
            .iter()
            .find(|execution| execution.id == id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("execution not found"))
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!("not exercised")
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        Ok(())
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        Ok(())
    }
}

impl AnAgent {
    /// Another execution on record beside the agent's, in `run` and started
    /// with `input`.
    fn beside(&self, run: Option<uuid::Uuid>, input: Value) -> Execution {
        let mut other = self.execution.clone();
        other.id = ExecutionId::new();
        other.input.workflow_execution_id = run;
        other.input.input = input;
        other
    }

    /// Put `others` on record beside the agent's own execution.
    fn on_record_with(&mut self, others: &[&Execution]) {
        let mut all = vec![self.execution.clone()];
        all.extend(others.iter().map(|other| (*other).clone()));
        self.w.service.execution_service = Arc::new(Executions(all));
    }

    /// A volume of ALICE's workspace whose file `path` says `says`.
    async fn volume_with(
        &self,
        files: &Files,
        name: &str,
        owner: VolumeOwnership,
        path: &str,
        says: &str,
    ) -> VolumeId {
        let class = match owner {
            VolumeOwnership::Persistent { .. } => StorageClass::persistent(),
            _ => StorageClass::ephemeral_hours(1),
        };
        let mut volume = Volume::new(
            name.to_string(),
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
        let volumes = self.w.service.fsal.volume_repository();
        volumes.save(&volume).await.unwrap();
        let file = files.dir.path().join(format!("hosts/{}/{path}", volume.id));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, says).unwrap();
        volume.id
    }
}

/// Such an agent names the executions and the volumes of its own run. Any
/// other is refused in the words of one that does not exist.
#[tokio::test]
async fn an_agent_of_such_a_run_reads_files_of_its_own_run_only() {
    for (input, src) in held() {
        let case = format!("{input} {src}");
        let mut agent = agent_of(input, src).await;
        let files = agent.with_files().await;
        let beside = agent.beside(Some(agent.run.id.0), json!({}));
        let earlier = agent.beside(Some(uuid::Uuid::new_v4()), json!({}));
        let alone = agent.beside(None, json!({}));
        agent.on_record_with(&[&beside, &earlier, &alone]);

        let of = |id: ExecutionId| json!({ "execution_id": id.to_string(), "path": "notes.txt" });
        let unknown = agent.calls(FILE, of(ExecutionId::new())).await;
        let unknown = unknown.expect_err("an unknown execution was not refused");
        for other in [&earlier, &alone] {
            assert!(agent.is_refused(FILE, of(other.id)).await, "{case}");
            let refused = agent.calls(FILE, of(other.id)).await.unwrap_err();
            assert_eq!(refused, unknown, "{case}");
        }
        for own in [agent.execution.id, beside.id] {
            assert!(!agent.is_refused(FILE, of(own)).await, "{case}");
        }

        for (owner, is_own) in [
            (VolumeOwnership::execution(beside.id), true),
            (VolumeOwnership::workflow(agent.run.id.0), true),
            (VolumeOwnership::execution(earlier.id), false),
            (VolumeOwnership::workflow(uuid::Uuid::new_v4()), false),
        ] {
            let what = format!("{case} {owner:?}");
            let volume = agent
                .volume_with(&files, "files", owner, "notes.txt", "first")
                .await;
            let args = json!({ "volume_id": volume.to_string(), "path": "/notes.txt" });
            assert_eq!(agent.is_refused(FILE, args).await, !is_own, "{what}");
        }
    }
}

/// One that was started from such a run names what the same run started, and
/// nothing another run did.
#[tokio::test]
async fn an_agent_started_from_such_a_run_reads_files_of_that_run_only() {
    let person = json!({ "run_event": "manual", "run_on": "trunk" });
    let from = |run: uuid::Uuid| json!({ "as": "proposed", "run": run.to_string() });
    let run = uuid::Uuid::new_v4();
    let agent = agent_of(json!({}), person).await;
    let mut agent = agent.started_from(from(run));
    let _files = agent.with_files().await;
    let in_the_run = agent.beside(Some(run), json!({}));
    let from_the_run = agent.beside(None, json!({ STARTED_FROM_INPUT_KEY: from(run) }));
    let from_another = agent.beside(
        None,
        json!({ STARTED_FROM_INPUT_KEY: from(uuid::Uuid::new_v4()) }),
    );
    agent.on_record_with(&[&in_the_run, &from_the_run, &from_another]);
    for (other, refused) in [
        (&in_the_run, false),
        (&from_the_run, false),
        (&from_another, true),
    ] {
        let args = json!({ "execution_id": other.id.to_string(), "path": "notes.txt" });
        assert_eq!(
            agent.is_refused(FILE, args).await,
            refused,
            "{:?}",
            other.input
        );
    }
}

/// An agent that a schedule starts is held as the run that changed the
/// schedule, and reads that run's files, whatever the input that run sent says
/// of where it comes from.
#[tokio::test]
async fn an_agent_of_a_schedule_is_held_as_the_run_that_changed_it() {
    use crate::domain::schedule::{Schedule, ScheduleDraft, SchedulePatch};
    let person = json!({ "run_event": "manual", "run_on": "trunk" });
    let (run, another) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let from = |run: uuid::Uuid| json!({ "as": "proposed", "run": run.to_string() });
    for sent in [
        json!({ "folder": "inbox" }),
        json!({ "carbon_pipeline": { "proposed": true } }),
        json!({ STARTED_FROM_INPUT_KEY: from(another) }),
    ] {
        let now = chrono::Utc::now();
        let draft: ScheduleDraft = serde_json::from_value(json!({
            "name": "Weekday triage",
            "target_kind": "agent",
            "target": "mail-triage",
            "recurrence": { "cron": "0 15 * * 1-5" },
        }))
        .unwrap();
        let mut schedule =
            Schedule::create(draft, &identity(ALICE), tenant(ALICE), now).expect("creates");
        let mut patch: SchedulePatch = serde_json::from_value(json!({ "input": sent })).unwrap();
        patch.started_from = Some(from(run));
        schedule
            .apply(patch, &identity(ALICE), now)
            .expect("changes");

        let agent = agent_of(json!({}), person.clone()).await;
        let mut agent = agent.started_from(from(run));
        agent.execution.input.input = schedule.start_input();
        let _files = agent.with_files().await;
        let of_the_run = agent.beside(Some(run), json!({}));
        let of_another = agent.beside(Some(another), json!({}));
        agent.on_record_with(&[&of_the_run, &of_another]);

        assert!(
            agent.is_refused("aegis.git.list", json!({})).await,
            "{sent}"
        );
        for (other, refused) in [(&of_the_run, false), (&of_another, true)] {
            let args = json!({ "execution_id": other.id.to_string(), "path": "notes.txt" });
            assert_eq!(agent.is_refused(FILE, args).await, refused, "{sent}");
        }
    }
}

/// A call whose run cannot be read is refused in words that are right for one
/// that only reads, too.
#[tokio::test]
async fn a_call_whose_run_cannot_be_read_is_told_that_it_was_not_made() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    agent.execution.input.workflow_execution_id = Some(uuid::Uuid::new_v4());
    agent.on_record_with(&[]);
    let id = agent.execution.id.to_string();
    for (tool, args) in [
        (FILE, json!({ "execution_id": id, "path": "notes.txt" })),
        ("aegis.git.list", json!({})),
        ("aegis.host_state.apply", json!({ "name": "motd" })),
    ] {
        let refused = agent.calls(tool, args).await.unwrap_err();
        assert!(refused.contains("The call was not made"), "{refused}");
        assert!(refused.contains("Try again"), "{refused}");
        assert!(!refused.contains("changed"), "{refused}");
    }
}

/// An agent whose parent is not on record could be of any run, so its call is
/// refused as one whose run cannot be read. With its parent on record it is
/// not.
#[tokio::test]
async fn an_agent_whose_parent_has_no_record_is_refused() {
    use crate::domain::execution::ExecutionHierarchy;
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    agent.execution.input.workflow_execution_id = None;
    let mut parent = agent.beside(None, json!({}));
    parent.hierarchy = ExecutionHierarchy::root(parent.id);
    agent.execution.hierarchy =
        ExecutionHierarchy::child(&parent.hierarchy, agent.execution.id).unwrap();

    agent.on_record_with(&[&parent]);
    assert!(!agent.is_refused("aegis.git.list", json!({})).await);

    agent.on_record_with(&[]);
    let id = agent.execution.id.to_string();
    for (tool, args) in [
        (FILE, json!({ "execution_id": id, "path": "notes.txt" })),
        ("aegis.git.list", json!({})),
        ("aegis.host_state.apply", json!({ "name": "motd" })),
    ] {
        assert!(agent.is_refused(tool, args.clone()).await, "{tool}");
        let refused = agent.calls(tool, args).await.unwrap_err();
        assert!(refused.contains("The call was not made"), "{refused}");
    }
    let start = json!({ "name": "fix-web" });
    assert!(agent.is_refused("aegis.workflow.run", start).await);
    assert!(agent.cards().await.is_empty());
}

/// What a run made is read from the run's own volume by such an agent, and
/// from the copy among its person's files by an agent of any other run.
#[tokio::test]
async fn an_agent_of_such_a_run_reads_what_it_made_in_its_runs_volume() {
    let [proposed, shadow] = held();
    let trunk = (json!({}), pipeline_on("trunk"));
    for ((input, src), says) in [(proposed, "first"), (shadow, "first"), (trunk, "copy")] {
        let case = format!("{input} {src}");
        let mut agent = agent_of(input, src).await;
        let files = agent.with_files().await;
        let mut made = agent.execution.clone();
        made.start();
        made.start_iteration("write".to_string()).unwrap();
        made.complete_iteration("done".to_string());
        let notes = ProducedFile {
            path: "/workspace/notes.txt".to_string(),
            size_bytes: 5,
            content_type: "text/plain".to_string(),
            volume_id: Some(files.own),
            path_in_volume: Some("/notes.txt".to_string()),
            declared: true,
        };
        made.store_produced_files(1, vec![notes]).unwrap();
        made.complete();
        let day = made.started_at.format("%Y-%m-%d");
        let run = made.id.0.simple().to_string();
        agent
            .volume_with(
                &files,
                CHAT_ATTACHMENTS_VOLUME_NAME,
                VolumeOwnership::persistent(ALICE),
                &format!("made/{day}-{}/notes.txt", &run[..8]),
                "copy",
            )
            .await;
        let executions = Arc::new(InMemoryExecutionRepository::new());
        executions
            .save_for_tenant(&tenant(ALICE), &made)
            .await
            .unwrap();
        agent.w.service.file_operations_service = Some(Arc::new(FileOperationsService::new(
            agent.w.service.fsal.clone(),
            executions,
            Arc::new(InMemoryAgentRepository::new()),
        )));

        let args = json!({ "execution_id": made.id.to_string(), "path": "notes.txt" });
        let read = agent.calls(FILE, args).await.unwrap();
        assert_eq!(read["content"], says, "{case}: {read}");
    }
}

/// Such an agent, and one that was started from such a run, uses none of its
/// person's repositories and saved scripts. An agent of the trunk's run is not
/// refused them.
#[tokio::test]
async fn an_agent_of_such_a_run_uses_no_repository_and_no_script_of_its_person() {
    let tools = [
        "aegis.git.clone",
        "aegis.git.list",
        "aegis.git.refresh",
        "aegis.git.delete",
        "aegis.git.status",
        "aegis.git.commit",
        "aegis.script.save",
        "aegis.script.list",
        "aegis.script.get",
        "aegis.script.update",
        "aegis.script.delete",
    ];
    let mut agents = Vec::new();
    for (input, src) in held() {
        agents.push((agent_of(input, src).await, true));
    }
    for held_as in ["proposed", "shadow"] {
        let agent = agent_of(json!({}), pipeline_on("trunk")).await;
        agents.push((agent.started_from(json!({ "as": held_as })), true));
    }
    agents.push((agent_of(json!({}), pipeline_on("trunk")).await, false));
    for (at, (agent, refused)) in agents.iter().enumerate() {
        for tool in tools {
            let args = json!({
                "binding_id": uuid::Uuid::new_v4().to_string(),
                "repo_url": "https://git.example.test/app.git",
                "label": "app",
            });
            assert_eq!(
                agent.is_refused(tool, args).await,
                *refused,
                "agent {at} {tool}"
            );
        }
        assert!(agent.cards().await.is_empty(), "agent {at}");
    }
}

/// The tools that save an agent or a workflow, or change how a saved one
/// stands.
const SAVING: [&str; 14] = [
    "aegis.agent.archive",
    "aegis.agent.create",
    "aegis.agent.demote",
    "aegis.agent.generate",
    "aegis.agent.promote",
    "aegis.agent.unarchive",
    "aegis.agent.update",
    "aegis.workflow.archive",
    "aegis.workflow.create",
    "aegis.workflow.demote",
    "aegis.workflow.generate",
    "aegis.workflow.promote",
    "aegis.workflow.unarchive",
    "aegis.workflow.update",
];

/// An agent of a proposed run and one of a shadow run, one started from each,
/// and an agent of the trunk's run on the trunk and on a lane; with each,
/// whether it is held.
async fn held_and_not() -> Vec<(AnAgent, bool)> {
    let mut agents = Vec::new();
    for (input, src) in held() {
        agents.push((agent_of(input, src).await, true));
    }
    for held_as in ["proposed", "shadow"] {
        let agent = agent_of(json!({}), pipeline_on("trunk")).await;
        agents.push((agent.started_from(json!({ "as": held_as })), true));
    }
    agents.push((agent_of(json!({}), pipeline_on("trunk")).await, false));
    agents.push((agent_of(on_a_lane(), pipeline_on("trunk")).await, false));
    agents
}

/// Such an agent, and one that was started from such a run, saves no agent and
/// no workflow and changes how none stands: its call is refused before its
/// tool and before anyone is asked. An agent of the trunk's run updates both
/// as before.
#[tokio::test]
async fn an_agent_of_such_a_run_saves_no_agent_and_no_workflow() {
    for (at, (agent, held)) in held_and_not().await.iter().enumerate() {
        let tools: &[&str] = if *held {
            &SAVING
        } else {
            &["aegis.agent.update", "aegis.workflow.update"]
        };
        for tool in tools {
            let args = json!({ "manifest_yaml": "kind: Agent", "name": "test-agent" });
            assert_eq!(
                agent.is_refused(tool, args).await,
                *held,
                "agent {at} {tool}"
            );
        }
        if *held {
            assert!(agent.cards().await.is_empty(), "agent {at}");
        }
    }
}

/// Such an agent cancels, archives and removes the executions of its own run
/// and those that were started from it, and the runs started from it. Any
/// other, its own run and one that does not exist are refused in the same
/// words. It ends no goal, and it answers no gate, not even of a run that it
/// started: a person does (AEGIS ADR-141 CLAUSE-1158).
#[tokio::test]
async fn an_agent_of_such_a_run_ends_only_what_its_run_started() {
    for (input, src) in held() {
        let case = format!("{input} {src}");
        let mut agent = agent_of(input, src).await;
        let own = agent.run.id.0;
        let from = |run: uuid::Uuid| json!({ STARTED_FROM_INPUT_KEY: { "as": "proposed", "run": run.to_string() } });
        let beside = agent.beside(Some(own), json!({}));
        let started = agent.beside(None, from(own));
        let earlier = agent.beside(Some(uuid::Uuid::new_v4()), json!({}));
        let from_another = agent.beside(None, from(uuid::Uuid::new_v4()));
        let alone = agent.beside(None, json!({}));
        agent.on_record_with(&[&beside, &started, &earlier, &from_another, &alone]);
        let unknown = ExecutionId::new();
        let of = |id: ExecutionId| json!({ "execution_id": id.to_string() });
        for tool in [
            "aegis.task.archive",
            "aegis.task.cancel",
            "aegis.task.remove",
            "aegis.task.unarchive",
        ] {
            for (id, refused) in [
                (agent.execution.id, false),
                (beside.id, false),
                (started.id, false),
                (earlier.id, true),
                (from_another.id, true),
                (alone.id, true),
                (unknown, true),
            ] {
                assert_eq!(
                    agent.is_refused(tool, of(id)).await,
                    refused,
                    "{case} {tool} {id}"
                );
            }
            assert_eq!(
                agent.calls(tool, of(unknown)).await.unwrap_err(),
                agent.calls(tool, of(alone.id)).await.unwrap_err(),
                "{case} {tool}"
            );
        }

        let started_run = run_with_input(&agent.w, ALICE, from(own)).await;
        let another = run_with_input(&agent.w, ALICE, json!({})).await;
        let from_another_run = run_with_input(&agent.w, ALICE, from(uuid::Uuid::new_v4())).await;
        for tool in [
            "aegis.workflow.cancel",
            "aegis.workflow.executions.archive",
            "aegis.workflow.executions.unarchive",
            "aegis.workflow.remove",
        ] {
            for (id, refused) in [
                (started_run, false),
                (another, true),
                (from_another_run, true),
                (own, true),
                (uuid::Uuid::new_v4(), true),
            ] {
                let args = json!({ "execution_id": id.to_string() });
                assert_eq!(
                    agent.is_refused(tool, args).await,
                    refused,
                    "{case} {tool} {id}"
                );
            }
        }
        for id in [started_run, another, from_another_run, own] {
            let args = json!({ "execution_id": id.to_string(), "response": "approved" });
            let told = agent.calls("aegis.workflow.signal", args).await.unwrap();
            assert_eq!(told["signalled"], false, "{case} {id}: {told}");
            let why = told["error"].as_str().unwrap();
            assert!(why.contains("a person must answer it"), "{case}: {why}");
        }

        let goal = json!({ "goal_id": uuid::Uuid::new_v4().to_string() });
        assert!(agent.is_refused("aegis.goal.cancel", goal).await, "{case}");
    }
}

/// One that was started from such a run ends what the same run started, and
/// nothing another run did.
#[tokio::test]
async fn an_agent_started_from_such_a_run_ends_only_what_that_run_started() {
    let person = json!({ "run_event": "manual", "run_on": "trunk" });
    let from = |run: uuid::Uuid| json!({ "as": "proposed", "run": run.to_string() });
    let run = uuid::Uuid::new_v4();
    let agent = agent_of(json!({}), person).await;
    let mut agent = agent.started_from(from(run));
    let in_the_run = agent.beside(Some(run), json!({}));
    let from_the_run = agent.beside(None, json!({ STARTED_FROM_INPUT_KEY: from(run) }));
    let from_another = agent.beside(
        None,
        json!({ STARTED_FROM_INPUT_KEY: from(uuid::Uuid::new_v4()) }),
    );
    agent.on_record_with(&[&in_the_run, &from_the_run, &from_another]);
    for (other, refused) in [
        (&in_the_run, false),
        (&from_the_run, false),
        (&from_another, true),
    ] {
        let args = json!({ "execution_id": other.id.to_string() });
        assert_eq!(
            agent.is_refused("aegis.task.cancel", args).await,
            refused,
            "{:?}",
            other.input
        );
    }
}

/// An agent of the trunk's run cancels and removes what its person may, and
/// is not refused the end of a goal.
#[tokio::test]
async fn an_agent_of_the_trunks_run_ends_what_its_person_may_end() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    let alone = agent.beside(None, json!({}));
    agent.on_record_with(&[&alone]);
    let another = run_with_input(&agent.w, ALICE, json!({})).await;
    for (tool, id) in [
        ("aegis.task.cancel", alone.id.0),
        ("aegis.task.remove", alone.id.0),
        ("aegis.task.archive", alone.id.0),
        ("aegis.workflow.executions.archive", another),
        ("aegis.workflow.cancel", another),
        ("aegis.workflow.remove", another),
    ] {
        let args = json!({ "execution_id": id.to_string() });
        assert!(!agent.is_refused(tool, args).await, "{tool}");
    }
    let goal = json!({ "goal_id": uuid::Uuid::new_v4().to_string() });
    assert!(!agent.is_refused("aegis.goal.cancel", goal).await);
}

/// A call that saves or ends something, made from a run that cannot be read,
/// is refused and told that it was not made.
#[tokio::test]
async fn a_saving_or_ending_call_whose_run_cannot_be_read_is_refused() {
    let mut agent = agent_of(json!({}), pipeline_on("trunk")).await;
    agent.execution.input.workflow_execution_id = Some(uuid::Uuid::new_v4());
    agent.on_record_with(&[]);
    for tool in [
        "aegis.agent.update",
        "aegis.workflow.update",
        "aegis.task.archive",
        "aegis.task.cancel",
        "aegis.workflow.cancel",
        "aegis.workflow.executions.archive",
        "aegis.goal.cancel",
    ] {
        let args = json!({
            "manifest_yaml": "kind: Agent",
            "execution_id": uuid::Uuid::new_v4().to_string(),
            "goal_id": uuid::Uuid::new_v4().to_string(),
        });
        assert!(agent.is_refused(tool, args.clone()).await, "{tool}");
        let refused = agent.calls(tool, args).await.unwrap_err();
        assert!(refused.contains("The call was not made"), "{refused}");
    }
    assert!(agent.cards().await.is_empty());
}
