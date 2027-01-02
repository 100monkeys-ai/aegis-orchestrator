// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # carbon-forge's own steps on a Carbon Forge tree (AEGIS ADR-147)
//!
//! AEGIS ADR-147 (Proposed, page revision 55541) builds `carbon-forge`, a
//! second built-in beside `the-forge` whose run works on a Carbon Forge
//! code tree instead of a git repository. Its DIFF, COMMIT and LAND are the
//! Action states `tree_diff`, `tree_write` and `tree_land` (C3), answered
//! by the interpreter's `run_repository_action`, as the-forge's are (AEGIS
//! ADR-142). `tree_write` writes the run's change to a lane of its own;
//! `tree_land` lands that lane as one changeset after the person's
//! approval, as `aegis.git.land` is gated (ADR-141 F8), and a conflict ends
//! with Carbon Forge's own sentence, which the template carries into
//! LAND_REFUSED (C5). A draft run's write lands nothing (C6).
//!
//! Carbon Forge is reached where every remote MCP tool is: the SEAL
//! gateway's `InvokeTool` (AEGIS ADR-132 H1 to H8), with the run's person's
//! credential for the binding the run's `contexts` chose. The gateway here
//! is a loopback one over TLS that records every call and answers each tool
//! as Carbon Forge at `76d62e5` answers it
//! (`apps/web/src/contexts/mcp/application/catalog-substrate.ts`,
//! `catalog.ts` `lanes.*`, `content/domain/lane.ts` `laneConflictRefusal`).
//!
//! The tree write is `trees.put` with `lane` (Zaru ADR-0068 D5 item 9a),
//! never `changesets.apply`, which takes only page and atom targets.
//!
//! | Clause | Test |
//! |---|---|
//! | C3: the tree actions are in the closed set | `the_tree_actions_are_actions_and_only_the_landing_touches_the_world` |
//! | C5: the landing is gated and listed to no agent | `the_tree_landing_is_gated_and_listed_to_no_agent` |
//! | C5, C6: the write goes to a lane of the run's own | `tree_write_puts_the_runs_change_on_a_lane_of_its_own_and_lands_nothing` |
//! | C5 with Carbon SCM R3.12 (ITEM-1112): a submodule's files stay its own tree's, its link kept | `tree_diff_and_tree_write_keep_a_submodule_link_and_leave_its_files_to_its_tree` |
//! | C5: the landing after approval, one changeset | `tree_land_lands_the_lane_as_one_changeset_after_the_persons_approval` |
//! | C5: a conflict, in Carbon Forge's own words | `a_conflicting_landing_answers_nuclear_notes_own_sentence` |
//! | Update `execution-token-2026-10-17` X3: the child, never the binding | `execution_token_carries_every_carbon_forge_call_of_the_run_never_the_binding` |
//! | X3: a run with no child is refused | `execution_token_absent_refuses_every_carbon_forge_call_of_the_run` |
//! | X5: the lane's owner is the run's person | `execution_token_run_lane_is_created_owned_by_the_runs_person` |
//! | Carbon Forge ADR-0228 D2, D5: a run raises and resolves an alert in its workspace | `alert_raise_raises_into_the_runs_workspace_with_the_runs_execution_token` |

mod carbon_forge_support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::oneshot;

use aegis_orchestrator_core::application::git_repo_service::RepositoryActionAnswer;
use aegis_orchestrator_core::application::tool_approval_service::ToolApprovalService;
use aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::fsal::AegisFSAL;
use aegis_orchestrator_core::domain::repository::{VolumeRepository, WorkflowExecutionRepository};
use aegis_orchestrator_core::domain::security_context::{
    Capability, SecurityContext, SecurityContextMetadata, SecurityContextRepository,
};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::tool_approval::{
    ToolApprovalDecision, ToolApprovalRequest, ToolApprovalStatus,
};
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::domain::workflow::{ActionName, WorkflowExecution};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryVolumeRepository, InMemoryWorkflowExecutionRepository,
};
use aegis_orchestrator_core::infrastructure::seal_gateway_proto::InvokeToolRequest;
use aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository;
use aegis_orchestrator_core::infrastructure::tool_router::ToolRouter;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

use carbon_forge_support::*;

fn landing_context() -> SecurityContext {
    SecurityContext {
        name: LANDING_CONTEXT.to_string(),
        description: "the landing's context".to_string(),
        capabilities: ["aegis.tree.*", "aegis.archive.*"]
            .into_iter()
            .map(|pattern| Capability {
                tool_pattern: pattern.to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            })
            .collect(),
        deny_list: vec![],
        metadata: SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

// ===========================================================================
// The fixture
// ===========================================================================

struct Fixture {
    service: Arc<ToolInvocationService>,
    /// The person's binding and the run's execution token, as the secret
    /// store keeps it.
    binding: Arc<OneBinding>,
    approvals: Arc<ToolApprovalService>,
    /// The runs' records.
    executions: Arc<InMemoryWorkflowExecutionRepository>,
    calls: Arc<Mutex<Vec<InvokeToolRequest>>>,
    tenant: TenantId,
    run: uuid::Uuid,
    /// The run's tree volume, as its materialization left it and its
    /// agents changed it.
    tree: PathBuf,
    _shutdown: oneshot::Sender<()>,
    _dirs: tempfile::TempDir,
}

/// A carbon-forge run of `PERSON`, its tree materialized from `REVISION`
/// into its volume `tree` and its README changed by its agents, as a start
/// leaves it: the run's `trees` entry names the workspace, path and
/// revision (C2) and the volume it was materialized into (C4); its
/// `contexts` chose the person's Carbon Forge binding.
async fn fixture() -> Fixture {
    fixture_answering(|_, _| {}).await
}

/// The fixture, its Carbon Forge answering as `answers` changes it.
async fn fixture_answering(
    answers: impl FnOnce(uuid::Uuid, &mut HashMap<String, Answer>),
) -> Fixture {
    fixture_of(answers, true).await
}

/// The fixture; with `materialized` false, the run's `trees` entry names
/// the tree and no volume, as a start of a workflow whose every state is an
/// Action needing only the tree's name leaves it (AEGIS ADR-149 C2).
async fn fixture_of(
    answers: impl FnOnce(uuid::Uuid, &mut HashMap<String, Answer>),
    materialized: bool,
) -> Fixture {
    fixture_holding(answers, materialized, true).await
}

/// The fixture; with `child` false, the run holds no execution token, as a
/// run whose start minted none (AEGIS ADR-147 Update
/// `execution-token-2026-10-17` X3).
async fn fixture_holding(
    answers: impl FnOnce(uuid::Uuid, &mut HashMap<String, Answer>),
    materialized: bool,
    child: bool,
) -> Fixture {
    fixture_started(answers, materialized, child, None).await
}

/// The fixture of a run started on the person's named lane `lane` (AEGIS
/// ADR-149 C2): its `trees` entry names the lane and the composition its
/// start materialized, in place of a trunk revision.
async fn fixture_on_lane(lane: &str) -> Fixture {
    fixture_started(|_, _| {}, true, true, Some(lane)).await
}

async fn fixture_started(
    answers: impl FnOnce(uuid::Uuid, &mut HashMap<String, Answer>),
    materialized: bool,
    child: bool,
    lane: Option<&str>,
) -> Fixture {
    let dirs = tempfile::tempdir().unwrap();
    let run = ExecutionId::new();
    let binding = Arc::new(if child {
        OneBinding::holding_child(run.0)
    } else {
        OneBinding::default()
    });
    let mut stub = nuclear_notes(run.0);
    answers(run.0, &mut stub.answers);
    let calls = stub.calls.clone();
    let (url, ca, shutdown) = serve_tls(stub, dirs.path()).await;

    let tenant = TenantId::consumer();
    let event_bus = Arc::new(EventBus::new(256));
    let volume_repo = Arc::new(InMemoryVolumeRepository::new());
    // The volume's path is its storage provider's, as a local_host volume's
    // is: under the provider's root on disk.
    let volume_path = PathBuf::from(format!("/aegis/volumes/{}/tree-of-the-run", tenant));
    let tree = dirs
        .path()
        .join("fsal")
        .join(volume_path.strip_prefix("/").unwrap());
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("README.md"), README_AFTER).unwrap();
    let volume = Volume::new(
        "tree".to_string(),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath { path: volume_path },
        64 * 1024 * 1024,
        VolumeOwnership::persistent(PERSON),
    )
    .unwrap();
    volume_repo.save(&volume).await.unwrap();
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(
            aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider::new(
                dirs.path().join("fsal"),
            )
            .unwrap(),
        ),
        volume_repo.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoEvents),
    ));
    let contexts = Arc::new(InMemorySecurityContextRepository::new());
    contexts.save(landing_context()).await.unwrap();
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let approvals = Arc::new(ToolApprovalService::new(
        Arc::new(InMemoryToolApprovalRepository::new()),
        event_bus.clone(),
    ));
    let service = tool_service_with(
        url,
        &ca,
        fsal,
        contexts,
        executions.clone(),
        approvals.clone(),
        binding.clone(),
    );

    let workflow = WorkflowParser::parse_yaml(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: carbon-forge-like
spec:
  initial_state: A
  states:
    A:
      kind: Action
      action: update_blackboard
      args:
        note: "true"
      transitions: []
"#,
    )
    .unwrap();
    let mut named = json!({
        "workspace": WORKSPACE,
        "path": TREE_PATH,
        "revision": REVISION,
        "volume_id": volume.id.0.to_string()
    });
    if !materialized {
        named.as_object_mut().unwrap().remove("volume_id");
    }
    if let Some(lane) = lane {
        let named = named.as_object_mut().unwrap();
        named.remove("revision");
        named.insert("lane".to_string(), json!(lane));
        named.insert("composition_hash".to_string(), json!(LANE_COMPOSITION));
    }
    let input = json!({
        "task": "the task",
        "trees": [named],
        "contexts": { SERVER: BINDING }
    });
    let mut execution =
        WorkflowExecution::new(&workflow, run, input, "aegis-system-operator".to_string());
    execution.tenant_id = tenant.clone();
    execution.initiating_user_sub = Some(PERSON.to_string());
    executions
        .save_for_tenant(&tenant, &execution)
        .await
        .unwrap();

    Fixture {
        service,
        binding,
        approvals,
        executions,
        calls,
        tenant,
        run: run.0,
        tree,
        _shutdown: shutdown,
        _dirs: dirs,
    }
}

impl Fixture {
    /// Each call Carbon Forge received: its tool and its arguments.
    fn calls(&self) -> Vec<(String, Value)> {
        calls_of(&self.calls)
    }

    /// Every call went to Carbon Forge, in the run's workspace, with the
    /// run's execution token, minted from the person's binding the run
    /// chose (AEGIS ADR-147 Update `execution-token-2026-10-17` X3).
    fn assert_each_call_is_the_persons_in_the_workspace(&self) {
        for call in self.calls.lock().unwrap().iter() {
            assert_eq!(call.server, SERVER, "{} went to {}", call.tool, call.server);
            let args: Value = serde_json::from_str(&call.arguments_json).unwrap();
            assert_eq!(
                args["workspace"].as_str(),
                Some(WORKSPACE),
                "{} did not name the run's workspace: {args}",
                call.tool
            );
            assert_eq!(
                call.credential.as_ref().map(|c| c.value.as_str()),
                Some(CHILD_TOKEN),
                "{} did not carry the run's execution token",
                call.tool
            );
        }
    }

    /// The one pending approval of `PERSON`, waited for.
    async fn pending(&self) -> ToolApprovalRequest {
        for _ in 0..100 {
            let pending = self
                .approvals
                .list_for_user(&self.tenant, PERSON, Some(ToolApprovalStatus::Pending))
                .await
                .unwrap();
            if let Some(request) = pending.into_iter().next() {
                return request;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!(
            "AEGIS ADR-147 C5: no landing waited at the gate; Carbon Forge received {:?}",
            self.calls().into_iter().map(|(t, _)| t).collect::<Vec<_>>()
        );
    }

    /// `tree_land`, run as the interpreter runs it, waiting on the gate.
    fn land(&self) -> tokio::task::JoinHandle<RepositoryActionAnswer> {
        let service = self.service.clone();
        let tenant = self.tenant.clone();
        let run = self.run;
        tokio::spawn(async move {
            service
                .run_repository_action(
                    &tenant,
                    run,
                    None,
                    "tree_land",
                    Some("carbon-forge: the task"),
                )
                .await
                .unwrap_or_else(|e| panic!("AEGIS ADR-147 C5: tree_land was not answered: {e}"))
        })
    }

    async fn approve(&self) -> ToolApprovalRequest {
        let request = self.pending().await;
        assert_eq!(
            request.tool_name, TREE_LAND_TOOL,
            "AEGIS ADR-147 C5: the landing waits at the gate as {}",
            request.tool_name
        );
        assert!(
            !self.calls().iter().any(|(t, _)| t == "lanes.land"),
            "AEGIS ADR-147 C5: the lane landed before the person answered"
        );
        self.approvals
            .decide(
                request.id,
                &self.tenant,
                PERSON,
                ToolApprovalDecision::Once,
                self.service.as_ref(),
            )
            .await
            .unwrap_or_else(|e| panic!("the approval was not taken: {e}"))
    }
}

async fn answered(
    landing: tokio::task::JoinHandle<RepositoryActionAnswer>,
) -> RepositoryActionAnswer {
    tokio::time::timeout(std::time::Duration::from_secs(30), landing)
        .await
        .expect("the landing did not answer after the approval")
        .expect("the landing's task did not panic")
}

// ===========================================================================
// C3: the closed set of actions
// ===========================================================================

#[test]
fn the_tree_actions_are_actions_and_only_the_landing_touches_the_world() {
    for (literal, touches) in [
        ("tree_diff", false),
        ("tree_write", false),
        ("tree_land", true),
    ] {
        let action = ActionName::from_literal(literal)
            .unwrap_or_else(|e| panic!("AEGIS ADR-147 C3: {literal} is not an action: {e}"));
        assert_eq!(action.as_str(), literal);
        assert!(
            ActionName::ALL.contains(&action),
            "AEGIS ADR-147 C3: {literal} is missing from ActionName::ALL"
        );
        assert_eq!(
            action.touches_the_world(),
            touches,
            "AEGIS ADR-147 C3, C5: {literal} touches the world: {}",
            action.touches_the_world()
        );
    }
}

// ===========================================================================
// C5: the landing's catalogue mark
// ===========================================================================

#[tokio::test]
async fn the_tree_landing_is_gated_and_listed_to_no_agent() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    assert!(
        router.requires_approval(TREE_LAND_TOOL),
        "AEGIS ADR-147 C5: {TREE_LAND_TOOL} does not wait at the approval gate"
    );
    let listed = router.list_tools().await.unwrap();
    assert!(
        !listed.iter().any(|t| t.name == TREE_LAND_TOOL),
        "AEGIS ADR-147 C5: {TREE_LAND_TOOL} is listed to agents"
    );
}

// ===========================================================================
// C5, C6: the write
// ===========================================================================

#[tokio::test]
async fn tree_write_puts_the_runs_change_on_a_lane_of_its_own_and_lands_nothing() {
    let fx = fixture().await;
    let answer = fx
        .service
        .run_repository_action(
            &fx.tenant,
            fx.run,
            None,
            "tree_write",
            Some("carbon-forge: the task"),
        )
        .await
        .unwrap_or_else(|e| panic!("AEGIS ADR-147 C5: tree_write never reached Carbon Forge: {e}"));
    assert_eq!(answer.sentence, None, "AEGIS ADR-147 C5: {answer:?}");

    let calls = fx.calls();
    let tools: Vec<&str> = calls.iter().map(|(t, _)| t.as_str()).collect();
    let lane = lane_of(fx.run);
    let created = calls
        .iter()
        .position(|(t, a)| t == "lanes.create" && a["label"].as_str() == Some(lane.as_str()));
    let put = calls.iter().position(|(t, a)| {
        t == "trees.put"
            && a["lane"].as_str() == Some(lane.as_str())
            && a["path"].as_str() == Some(TREE_PATH)
    });
    let (Some(created), Some(put)) = (created, put) else {
        panic!(
            "AEGIS ADR-147 C5: the run's change was not put on its lane {lane}: Carbon Forge received {tools:?}"
        );
    };
    assert!(
        created < put,
        "the lane was created after the write: {tools:?}"
    );
    let new_readme = sha256_hex(README_AFTER.as_bytes());
    let uploaded = calls
        .iter()
        .position(|(t, a)| t == "blobs.put" && a["sha256"].as_str() == Some(new_readme.as_str()));
    assert!(
        uploaded.is_some_and(|u| u < put),
        "AEGIS ADR-147 C5: the changed README's bytes were not stored before the tree: {tools:?}"
    );
    let entries = calls[put].1["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        entries,
        vec![json!({ "path": "README.md", "mode": "100644", "sha256": new_readme })],
        "AEGIS ADR-147 C5: the lane's tree is not the run's volume"
    );
    assert_eq!(
        calls[put].1["intent"].as_str(),
        Some("carbon-forge: the task"),
        "the write's intent is the step's message"
    );
    assert!(
        !tools.contains(&"lanes.land") && !tools.contains(&"changesets.apply"),
        "AEGIS ADR-147 C6: a write landed or wrote the trunk: {tools:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(t, a)| t == "trees.put" && a.get("lane").is_none()),
        "AEGIS ADR-147 C5: the trunk's tree was written: {tools:?}"
    );
    assert_eq!(
        answer.branch, lane,
        "AEGIS ADR-147 C5: the write does not answer its lane"
    );
    assert_eq!(
        std::fs::read_to_string(fx.tree.join("README.md")).unwrap(),
        README_AFTER,
        "the write changed the run's volume"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

/// The mode of the volume file `path`, set as a step's `chmod` sets it.
fn chmod(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The entries the run `fx` put on its lane.
async fn entries_written(fx: &Fixture) -> Value {
    let answer = fx
        .service
        .run_repository_action(
            &fx.tenant,
            fx.run,
            None,
            "tree_write",
            Some("carbon-forge: the task"),
        )
        .await
        .unwrap_or_else(|e| panic!("tree_write never reached Carbon Forge: {e}"));
    assert_eq!(answer.sentence, None, "{answer:?}");
    fx.calls()
        .into_iter()
        .find(|(t, _)| t == "trees.put")
        .map(|(_, a)| a["entries"].clone())
        .unwrap_or_else(|| panic!("no tree was put: {:?}", fx.calls()))
}

/// A step's `chmod +x` is a change of the run like any other: the diff names
/// it and the lane holds it, for a file of the tree whose bytes are as they
/// were and for a new file.
#[tokio::test]
async fn a_file_a_step_made_executable_is_executable_on_the_runs_lane() {
    let fx = fixture().await;
    std::fs::write(fx.tree.join("README.md"), README_BEFORE).unwrap();
    chmod(&fx.tree.join("README.md"), 0o755);
    let script = "#!/bin/sh\n";
    std::fs::write(fx.tree.join("run.sh"), script).unwrap();
    chmod(&fx.tree.join("run.sh"), 0o755);

    let diff = fx
        .service
        .run_repository_action(&fx.tenant, fx.run, None, "tree_diff", None)
        .await
        .unwrap_or_else(|e| panic!("tree_diff never reached Carbon Forge: {e}"))
        .diff
        .unwrap_or_default();
    assert!(
        diff.contains("diff --git a/README.md b/README.md\nold mode 100644\nnew mode 100755\n"),
        "the diff does not name the changed mode: {diff}"
    );
    assert!(
        diff.contains("diff --git a/run.sh b/run.sh\nnew file mode 100755\n--- /dev/null\n"),
        "the diff does not name the new file's mode: {diff}"
    );

    assert_eq!(
        entries_written(&fx).await,
        json!([
            { "path": "README.md", "mode": "100755", "sha256": sha256_hex(README_BEFORE.as_bytes()) },
            { "path": "run.sh", "mode": "100755", "sha256": sha256_hex(script.as_bytes()) }
        ]),
        "the lane does not hold the modes the run left"
    );
}

/// A run recorded before modes were kept wrote every file 0644. Its write
/// takes no executable bit from a file of the tree that no step touched.
#[tokio::test]
async fn a_file_whose_mode_no_step_changed_keeps_its_trees_mode() {
    let fx = fixture_answering(|_, answers| {
        let mut tree = materialized();
        tree["entries"][0]["mode"] = json!("100755");
        answers.insert("trees.materialize".to_string(), Answer::Result(tree));
    })
    .await;
    chmod(&fx.tree.join("README.md"), 0o644);
    assert_eq!(
        entries_written(&fx).await,
        json!([
            { "path": "README.md", "mode": "100755", "sha256": sha256_hex(README_AFTER.as_bytes()) }
        ]),
        "a mode no step changed was written as changed"
    );
}

/// The run's volume holds a submodule link's files under the link's path, as
/// its materialization put them there (ITEM-1112). They are the referenced
/// tree's, pinned by the link's commit and reference (Carbon SCM R3.12):
/// the run's diff and write are of its own tree, whose entries keep the
/// link as the revision has it and never name a path inside it (R3.13).
#[tokio::test]
async fn tree_diff_and_tree_write_keep_a_submodule_link_and_leave_its_files_to_its_tree() {
    let fx = fixture_answering(|_, answers| {
        answers.insert("trees.materialize".to_string(), materialize_with_link());
    })
    .await;
    let proto = fx.tree.join(PROTO_FILE);
    std::fs::create_dir_all(proto.parent().unwrap()).unwrap();
    std::fs::write(&proto, PROTO_BYTES).unwrap();

    let diffed = fx
        .service
        .run_repository_action(&fx.tenant, fx.run, None, "tree_diff", None)
        .await
        .unwrap_or_else(|e| panic!("tree_diff never reached Carbon Forge: {e}"));
    let diff = diffed.diff.clone().unwrap_or_default();
    assert!(
        diff.contains("README.md") && !diff.contains(PROTO_FILE),
        "ITEM-1112: the run's diff is not of its own tree's files: {diff}"
    );

    let answer = fx
        .service
        .run_repository_action(
            &fx.tenant,
            fx.run,
            None,
            "tree_write",
            Some("carbon-forge: the task"),
        )
        .await
        .unwrap_or_else(|e| panic!("tree_write never reached Carbon Forge: {e}"));
    assert_eq!(answer.sentence, None, "AEGIS ADR-147 C5: {answer:?}");
    let calls = fx.calls();
    let entries = calls
        .iter()
        .find(|(t, _)| t == "trees.put")
        .map(|(_, a)| a["entries"].clone())
        .unwrap_or_else(|| panic!("AEGIS ADR-147 C5: no tree was put: {calls:?}"));
    assert_eq!(
        entries,
        json!([
            {
                "path": "README.md",
                "mode": "100644",
                "sha256": sha256_hex(README_AFTER.as_bytes())
            },
            { "path": LINK_PATH, "mode": "160000", "commit": LINK_COMMIT, "ref": LINK_REF }
        ]),
        "Carbon SCM R3.12, R3.13: the run's write did not keep the link as the revision has it, or named a file inside it"
    );
    assert!(
        !calls.iter().any(|(t, a)| t == "blobs.put"
            && a["sha256"].as_str() == Some(sha256_hex(PROTO_BYTES.as_bytes()).as_str())),
        "ITEM-1112: the submodule's file was stored as the run's own"
    );
}

// ===========================================================================
// AEGIS ADR-147 Update `execution-token-2026-10-17` X3, X5: the run's own
// token
// ===========================================================================

#[tokio::test]
async fn execution_token_carries_every_carbon_forge_call_of_the_run_never_the_binding() {
    let fx = fixture().await;
    let answer = fx
        .service
        .run_repository_action(
            &fx.tenant,
            fx.run,
            None,
            "tree_write",
            Some("carbon-forge: the task"),
        )
        .await
        .unwrap();
    assert_eq!(answer.sentence, None, "{answer:?}");
    let calls = fx.calls.lock().unwrap().clone();
    assert!(!calls.is_empty(), "tree_write reached no Carbon Forge tool");
    for call in &calls {
        let credential = call.credential.as_ref().map(|c| c.value.as_str());
        assert_eq!(
            credential,
            Some(CHILD_TOKEN),
            "X3: the run's call of {} did not carry its execution token",
            call.tool
        );
        assert_ne!(
            credential,
            Some(TOKEN),
            "X3: the run's call of {} carried the binding",
            call.tool
        );
    }
}

#[tokio::test]
async fn execution_token_absent_refuses_every_carbon_forge_call_of_the_run() {
    let fx = fixture_holding(|_, _| {}, true, false).await;
    for (action, message) in [
        ("tree_diff", None),
        ("tree_write", Some("carbon-forge: the task")),
    ] {
        let answer = fx
            .service
            .run_repository_action(&fx.tenant, fx.run, None, action, message)
            .await
            .unwrap();
        assert_eq!(
            answer.sentence.as_deref(),
            Some(aegis_orchestrator_core::domain::execution_token::RUN_HOLDS_NO_EXECUTION_TOKEN),
            "X3: {action} of a run holding no execution token was not refused: {answer:?}"
        );
    }
    assert!(
        fx.calls().is_empty(),
        "X3: a run holding no execution token reached Carbon Forge: {:?}",
        fx.calls()
    );
}

#[tokio::test]
async fn execution_token_run_lane_is_created_owned_by_the_runs_person() {
    let fx = fixture().await;
    let answer = fx
        .service
        .run_repository_action(
            &fx.tenant,
            fx.run,
            None,
            "tree_write",
            Some("carbon-forge: the task"),
        )
        .await
        .unwrap();
    assert_eq!(answer.sentence, None, "{answer:?}");
    let created: Vec<Value> = fx
        .calls()
        .into_iter()
        .filter(|(t, _)| t == "lanes.create")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(created.len(), 1, "one lane was created: {created:?}");
    assert_eq!(
        created[0]["owner"].as_str(),
        Some(NN_USER_ID),
        "X5, NN ADR-0193 L7: the run's lane is not owned by its person: {}",
        created[0]
    );
    assert!(fx.binding.holds_child(fx.run));
}

// ===========================================================================
// C5: the landing
// ===========================================================================

#[tokio::test]
async fn tree_land_lands_the_lane_as_one_changeset_after_the_persons_approval() {
    let fx = fixture().await;
    let landing = fx.land();
    let decided = fx.approve().await;
    assert_eq!(decided.error, None, "the approved landing was not run");
    let answer = answered(landing).await;

    assert_eq!(answer.sentence, None, "AEGIS ADR-147 C5: {answer:?}");
    let lands: Vec<Value> = fx
        .calls()
        .into_iter()
        .filter(|(t, _)| t == "lanes.land")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        lands.len(),
        1,
        "AEGIS ADR-147 C5: one landing, as one changeset"
    );
    assert_eq!(lands[0]["label"].as_str(), Some(lane_of(fx.run).as_str()));
    assert_eq!(lands[0]["intent"].as_str(), Some("carbon-forge: the task"));
    assert_ne!(
        lands[0]["dry_run"],
        json!(true),
        "the landing was only predicted"
    );
    assert_eq!(
        answer.commit_sha.as_deref(),
        Some("c4a9e5e1-0000-4000-8000-000000000003"),
        "AEGIS ADR-147 C5: the landing does not answer its changeset"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

/// ITEM-370: the landing's card shows the lane, who made it, its patches and
/// its files, and the approved landing names the composition the card
/// showed, so Carbon Forge refuses a lane changed since.
#[tokio::test]
async fn the_landings_card_shows_what_lands_and_the_landing_names_its_composition() {
    let fx = fixture().await;
    let landing = fx.land();
    let summary = fx.pending().await.summary;
    for shown in [
        format!("tree: {TREE_PATH}"),
        format!("lane: {}", lane_of(fx.run)),
        "made_by: you".to_string(),
        format!("1. {TREE_PATH}: carbon-forge: the task"),
        format!("2. {TREE_PATH}: a second change"),
        "3: README.md, src/new.rs, src/old.rs (removed)".to_string(),
        format!("composition_hash: {LANE_COMPOSITION}"),
    ] {
        assert!(
            summary.contains(&shown),
            "the card does not show `{shown}`: {summary}"
        );
    }
    fx.approve().await;
    answered(landing).await;
    let lands: Vec<Value> = fx
        .calls()
        .into_iter()
        .filter(|(t, _)| t == "lanes.land")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(lands.len(), 1, "one landing");
    assert_eq!(
        lands[0]["expected_composition_hash"].as_str(),
        Some(LANE_COMPOSITION),
        "the landing does not name the composition its card showed: {}",
        lands[0]
    );
}

/// ITEM-370: a lane that cannot be read is put to nobody.
#[tokio::test]
async fn a_landing_whose_lane_cannot_be_read_asks_nobody() {
    let fx = fixture_answering(|_, answers| {
        answers.insert(
            "lanes.get".to_string(),
            Answer::RemoteError("Lane not found.".to_string()),
        );
    })
    .await;
    let answer = answered(fx.land()).await;
    assert_eq!(
        answer.sentence.as_deref(),
        Some("Lane not found."),
        "{answer:?}"
    );
    assert!(!fx.calls().iter().any(|(t, _)| t == "lanes.land"));
}

#[tokio::test]
async fn tree_write_on_a_run_started_on_a_named_lane_puts_the_change_on_that_lane() {
    let fx = fixture_on_lane(LANE).await;
    let answer = fx
        .service
        .run_repository_action(
            &fx.tenant,
            fx.run,
            None,
            "tree_write",
            Some("carbon-forge: the task"),
        )
        .await
        .unwrap_or_else(|e| panic!("AEGIS ADR-149 C2: tree_write never reached Carbon Forge: {e}"));
    assert_eq!(answer.sentence, None, "AEGIS ADR-149 C2: {answer:?}");

    let calls = fx.calls();
    let tools: Vec<&str> = calls.iter().map(|(t, _)| t.as_str()).collect();
    assert!(
        !tools.contains(&"lanes.create"),
        "AEGIS ADR-149 C2: the person's lane was created again: {tools:?}"
    );
    let puts: Vec<&Value> = calls
        .iter()
        .filter(|(t, _)| t == "trees.put")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(puts.len(), 1, "one write: {tools:?}");
    assert_eq!(
        puts[0]["lane"].as_str(),
        Some(LANE),
        "AEGIS ADR-149 C2: the run's change went to a lane other than the one it started on"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

#[tokio::test]
async fn tree_land_on_a_run_started_on_a_named_lane_lands_that_lane() {
    let fx = fixture_on_lane(LANE).await;
    let landing = fx.land();
    let decided = fx.approve().await;
    assert_eq!(decided.error, None, "the approved landing was not run");
    let answer = answered(landing).await;

    assert_eq!(answer.sentence, None, "AEGIS ADR-149 C2: {answer:?}");
    let lands: Vec<Value> = fx
        .calls()
        .into_iter()
        .filter(|(t, _)| t == "lanes.land")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(lands.len(), 1, "one landing");
    assert_eq!(
        lands[0]["label"].as_str(),
        Some(LANE),
        "AEGIS ADR-149 C2: the landing was not of the lane the run started on"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

#[tokio::test]
async fn a_conflicting_landing_answers_nuclear_notes_own_sentence() {
    // Carbon Forge's own refusal (`content/domain/lane.ts`
    // `laneConflictRefusal` at `76d62e5`), relayed as the gateway relays a
    // remote tool's error.
    let sentence = |run: uuid::Uuid| {
        format!(
            "Lane {} has 1 conflict with the trunk; the first: tree {TREE_PATH} patch 1 entry \"README.md\": trunk_changed_entry. Nothing was written.",
            lane_of(run)
        )
    };
    let fx = fixture_answering(|run, answers| {
        answers.insert("lanes.land".to_string(), Answer::RemoteError(sentence(run)));
    })
    .await;
    let landing = fx.land();
    fx.approve().await;
    let answer = answered(landing).await;

    assert_eq!(
        answer.sentence.as_deref(),
        Some(sentence(fx.run).as_str()),
        "AEGIS ADR-147 C5: a conflicting landing does not answer Carbon Forge's own sentence: {answer:?}"
    );
    assert_eq!(
        answer.commit_sha, None,
        "a refused landing answers a changeset"
    );
}

// ===========================================================================
// AEGIS ADR-149: a deploy keys to a cut (C1, C2)
// ===========================================================================

/// The push's gated tool (AEGIS ADR-149 C2), as `tool_router.rs` names it.
const ARCHIVE_PUSH_TOOL: &str = "aegis.archive.push";

/// The snapshot Carbon Forge answers a cut with (`catalog-snapshots.ts`
/// 145 to 162 at `4569806`: the snapshot's header and `cut`).
const SNAPSHOT_ID: &str = "5a9c0e11-0000-4000-8000-000000000004";

fn snapshot_answer(cut: &str) -> Answer {
    Answer::Result(json!({
        "snapshot_id": SNAPSHOT_ID,
        "predecessor_id": null,
        "entry_count": 4,
        "cut": cut
    }))
}

/// A run of `action` as the interpreter runs it, waiting on the gate when
/// the action is gated.
fn run_action(
    fx: &Fixture,
    action: &'static str,
    message: Option<&'static str>,
) -> tokio::task::JoinHandle<RepositoryActionAnswer> {
    let service = fx.service.clone();
    let tenant = fx.tenant.clone();
    let run = fx.run;
    tokio::spawn(async move {
        service
            .run_repository_action(&tenant, run, None, action, message)
            .await
            .unwrap_or_else(|e| panic!("AEGIS ADR-149: {action} was not answered: {e}"))
    })
}

#[test]
fn the_deploy_actions_are_actions_naming_the_tree_and_only_the_push_touches_the_world() {
    for (literal, touches) in [
        ("tree_cut", false),
        ("archive_render", false),
        ("archive_push", true),
    ] {
        let action = ActionName::from_literal(literal)
            .unwrap_or_else(|e| panic!("AEGIS ADR-149 C1, C2: {literal} is not an action: {e}"));
        assert_eq!(action.as_str(), literal);
        assert!(
            ActionName::ALL.contains(&action),
            "AEGIS ADR-149: {literal} is missing from ActionName::ALL"
        );
        assert_eq!(
            action.touches_the_world(),
            touches,
            "AEGIS ADR-149 C1, C2: {literal} touches the world: {}",
            action.touches_the_world()
        );
        assert_eq!(
            format!("{:?}", action.needs()),
            "RunTreeRef",
            "AEGIS ADR-149 C2: {literal} needs the run's tree materialized, not only named"
        );
    }
    let no_args = HashMap::new();
    let cut = HashMap::from([("cut".to_string(), "v1.2".to_string())]);
    let tree_cut = ActionName::from_literal("tree_cut").unwrap();
    assert!(tree_cut.check_args(&no_args).is_ok() && tree_cut.check_args(&cut).is_ok());
    let render = ActionName::from_literal("archive_render").unwrap();
    assert!(
        render.check_args(&no_args).is_err() && render.check_args(&cut).is_ok(),
        "AEGIS ADR-149 C2: archive_render requires its cut"
    );
    let push = ActionName::from_literal("archive_push").unwrap();
    assert!(push.check_args(&no_args).is_ok() && push.check_args(&cut).is_err());
}

#[tokio::test]
async fn tree_cut_names_the_landed_run_with_the_given_cut_or_forge_and_its_execution_id() {
    // Given: the state's `cut` argument, carried as the step's message.
    let fx = fixture_answering(|_, answers| {
        answers.insert("snapshots.cut".to_string(), snapshot_answer("v1.2"));
    })
    .await;
    let answer = answered(run_action(&fx, "tree_cut", Some("v1.2"))).await;
    assert_eq!(answer.sentence, None, "AEGIS ADR-149 C1: {answer:?}");
    let cuts: Vec<Value> = fx
        .calls()
        .into_iter()
        .filter(|(t, _)| t == "snapshots.cut")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        cuts.len(),
        1,
        "AEGIS ADR-149 C1: tree_cut did not cut one snapshot: Carbon Forge received {:?}",
        fx.calls().into_iter().map(|(t, _)| t).collect::<Vec<_>>()
    );
    assert_eq!(cuts[0]["name"].as_str(), Some("v1.2"));
    assert_eq!(
        (answer.git_ref.as_str(), answer.commit_sha.as_deref()),
        ("v1.2", Some(SNAPSHOT_ID)),
        "AEGIS ADR-149 C1: the cut rides `ref` and the snapshot `commit_sha`: {answer:?}"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();

    // Default: forge-<execution id>, a name Carbon Forge's cut pattern
    // admits (snapshot.ts:240 at 4569806: no slash).
    let fx = fixture_answering(|run, answers| {
        answers.insert(
            "snapshots.cut".to_string(),
            snapshot_answer(&format!("forge-{run}")),
        );
    })
    .await;
    let answer = answered(run_action(&fx, "tree_cut", None)).await;
    let default = format!("forge-{}", fx.run);
    let named = fx
        .calls()
        .into_iter()
        .find(|(t, _)| t == "snapshots.cut")
        .map(|(_, a)| a["name"].clone());
    assert_eq!(
        named,
        Some(json!(default)),
        "AEGIS ADR-149 C1: a cut with no name is not forge-<execution id>"
    );
    assert_eq!(default.len(), 42);
    assert!(default
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')));
    assert_eq!(answer.git_ref, default, "{answer:?}");
}

#[tokio::test]
async fn archive_render_renders_the_cut_of_a_tree_named_and_not_materialized() {
    let fx = fixture_of(
        |_, answers| {
            answers.insert(
                "archives.render".to_string(),
                Answer::Result(json!({
                    "tree_id": "8a1f3b2c-0000-4000-8000-000000000001",
                    "tree_revision_id": 4243,
                    "commit_sha1": "0123456789abcdef0123456789abcdef01234567",
                    "tree_sha1": "89abcdef0123456789abcdef0123456789abcdef",
                    "parent_sha1": null,
                    "cut": "v1.2",
                    "snapshot_id": SNAPSHOT_ID,
                    "ref": { "name": "refs/heads/main", "previous_sha1": null, "moved": true },
                    "tag": { "name": "refs/tags/nn/v1.2", "sha1": "fedcba9876543210fedcba9876543210fedcba98" },
                    "held": { "commit": false, "blob_ids": 1, "blobs": 1 }
                })),
            );
        },
        false,
    )
    .await;
    let answer = answered(run_action(&fx, "archive_render", Some("v1.2"))).await;
    assert_eq!(answer.sentence, None, "AEGIS ADR-149 C2: {answer:?}");
    let calls = fx.calls();
    let tools: Vec<&str> = calls.iter().map(|(t, _)| t.as_str()).collect();
    let renders: Vec<&Value> = calls
        .iter()
        .filter(|(t, _)| t == "archives.render")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        renders.len(),
        1,
        "AEGIS ADR-149 C2: archive_render did not render once: Carbon Forge received {tools:?}"
    );
    assert_eq!(renders[0]["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(renders[0]["cut"].as_str(), Some("v1.2"));
    assert!(
        !tools
            .iter()
            .any(|t| *t == "trees.materialize" || t.starts_with("blobs.")),
        "AEGIS ADR-149 C2: the render read the tree's files: {tools:?}"
    );
    assert_eq!(
        answer.commit_sha.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567"),
        "AEGIS ADR-149 C2: the render does not answer its commit_sha1: {answer:?}"
    );
    assert_eq!(answer.git_ref, "refs/tags/nn/v1.2", "the tag rides `ref`");
    assert_eq!(answer.branch, SNAPSHOT_ID, "the snapshot rides `branch`");
    let rendered: Value =
        serde_json::from_str(answer.diff.as_deref().unwrap_or("null")).unwrap_or_default();
    assert_eq!(
        rendered["tree_revision_id"],
        json!(4243),
        "the render's own answer rides `diff`: {answer:?}"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

#[tokio::test]
async fn the_archive_push_is_gated_and_listed_to_no_agent() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    assert!(
        router.requires_approval(ARCHIVE_PUSH_TOOL),
        "AEGIS ADR-149 C2: {ARCHIVE_PUSH_TOOL} does not wait at the approval gate"
    );
    let listed = router.list_tools().await.unwrap();
    assert!(
        !listed.iter().any(|t| t.name == ARCHIVE_PUSH_TOOL),
        "AEGIS ADR-149 C2: {ARCHIVE_PUSH_TOOL} is listed to agents"
    );
}

/// The remote of the run's tree's archive.
const REMOTE: &str = "https://github.com/100monkeys-ai/aegis-platform-deployment.git";

/// The workspace's cuts as `cuts.list` answers them, the newest first.
fn cuts_answer(names: &[&str]) -> Value {
    let cuts: Vec<Value> = names
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "snapshot_id": SNAPSHOT_ID,
                "created_at": "2026-12-23T18:39:57.960Z",
                "created_by": NN_USER_ID
            })
        })
        .collect();
    json!({ "cuts": cuts, "next_offset": null })
}

/// The archive's commit of the cut `cut`, as this fixture renders it.
fn commit_of_cut(cut: &str) -> String {
    sha256_hex(cut.as_bytes())[..40].to_string()
}

/// Carbon Forge's answers about the archive of the run's tree: `cuts`, each
/// one rendered but `latest`, a cut no archive holds yet.
fn archive_answers(answers: &mut HashMap<String, Answer>, cuts: Answer) {
    answers.insert("cuts.list".to_string(), cuts);
    answers.insert(
        "trees.get".to_string(),
        Answer::Result(json!({
            "path": TREE_PATH,
            "archive_remote": { "host": "github", "lanes": "off", "remote": REMOTE }
        })),
    );
    answers.insert(
        "archives.deploy_status".to_string(),
        Answer::by(|args| {
            let cut = args["cut"].as_str().unwrap_or_default();
            if cut == "latest" {
                return Answer::RemoteError("The cut latest is not rendered.".to_string());
            }
            Answer::Result(json!({
                "cut": cut,
                "commit_id": commit_of_cut(cut),
                "remote": REMOTE,
                "summary": "none",
                "runs": [],
                "push_job": { "state": "done", "pushed_sha": commit_of_cut("v1.1") }
            }))
        }),
    );
}

/// The person's "yes" to the push that waits, and what the run answers.
async fn approve_the_push(
    fx: &Fixture,
    pushing: tokio::task::JoinHandle<RepositoryActionAnswer>,
) -> (ToolApprovalRequest, RepositoryActionAnswer) {
    let request = fx.pending().await;
    assert_eq!(request.tool_name, ARCHIVE_PUSH_TOOL);
    fx.approvals
        .decide(
            request.id,
            &fx.tenant,
            PERSON,
            ToolApprovalDecision::Once,
            fx.service.as_ref(),
        )
        .await
        .unwrap_or_else(|e| panic!("the approval was not taken: {e}"));
    (request, answered(pushing).await)
}

/// ITEM-370: the push's card shows the newest cut the archive holds, its
/// commit, the remote, what the remote has and what goes there.
#[tokio::test]
async fn the_archive_pushs_card_shows_the_cut_the_remote_and_what_goes() {
    let fx = fixture_of(
        |_, answers| {
            archive_answers(
                answers,
                Answer::Result(cuts_answer(&["latest", "v1.2", "v1.1"])),
            );
        },
        false,
    )
    .await;
    let pushing = run_action(&fx, "archive_push", None);
    let (request, answer) = approve_the_push(&fx, pushing).await;
    let commit = commit_of_cut("v1.2");
    for shown in [
        format!("tree: {TREE_PATH}"),
        "cut: v1.2".to_string(),
        "made_by: you".to_string(),
        format!("commit: {commit}"),
        format!("remote: {REMOTE}"),
        format!("remote_has: {}", commit_of_cut("v1.1")),
        format!("sends: main at {commit}, and the tag of every cut the archive holds"),
    ] {
        assert!(
            request.summary.lines().any(|line| line == shown),
            "the card has no line `{shown}`: {}",
            request.summary
        );
    }
    assert_eq!(answer.sentence, None, "{answer:?}");
    assert!(fx.calls().iter().any(|(t, _)| t == "archives.push"));
}

/// ITEM-370: an archive that holds a newer cut than the card showed is not
/// pushed.
#[tokio::test]
async fn an_archive_push_whose_archive_moved_after_the_card_sends_nothing() {
    let fx = fixture_of(
        |_, answers| {
            let cuts = Answer::sequence([
                cuts_answer(&["v1.2", "v1.1"]),
                cuts_answer(&["v1.3", "v1.2", "v1.1"]),
            ]);
            archive_answers(answers, cuts);
        },
        false,
    )
    .await;
    let pushing = run_action(&fx, "archive_push", None);
    let (_, answer) = approve_the_push(&fx, pushing).await;
    assert_eq!(
        answer.sentence.as_deref(),
        Some("What this call changes was changed after you approved it; nothing was changed."),
        "{answer:?}"
    );
    assert!(
        !fx.calls().iter().any(|(t, _)| t == "archives.push"),
        "an archive its person did not see was pushed"
    );
}

#[tokio::test]
async fn archive_push_queues_the_push_only_after_the_persons_approval() {
    let fx = fixture_of(
        |_, answers| {
            archive_answers(answers, Answer::Result(cuts_answer(&["v1.2"])));
            answers.insert(
                "archives.push".to_string(),
                Answer::Result(json!({
                    "tree_id": "8a1f3b2c-0000-4000-8000-000000000001",
                    "path": TREE_PATH,
                    "remote": "https://github.com/100monkeys-ai/aegis-platform-deployment.git",
                    "job_id": "7b0b0b0b-0000-4000-8000-000000000005",
                    "queued": true
                })),
            );
        },
        false,
    )
    .await;
    let pushing = run_action(&fx, "archive_push", None);
    let request = fx.pending().await;
    assert_eq!(
        request.tool_name, ARCHIVE_PUSH_TOOL,
        "AEGIS ADR-149 C2: the push waits at the gate as {}",
        request.tool_name
    );
    assert!(
        !fx.calls().iter().any(|(t, _)| t == "archives.push"),
        "AEGIS ADR-149 C2: the archive was pushed before the person answered"
    );
    let decided = fx
        .approvals
        .decide(
            request.id,
            &fx.tenant,
            PERSON,
            ToolApprovalDecision::Once,
            fx.service.as_ref(),
        )
        .await
        .unwrap_or_else(|e| panic!("the approval was not taken: {e}"));
    assert_eq!(decided.error, None, "the approved push was not run");
    let answer = answered(pushing).await;
    assert_eq!(answer.sentence, None, "AEGIS ADR-149 C2: {answer:?}");
    let pushes: Vec<Value> = fx
        .calls()
        .into_iter()
        .filter(|(t, _)| t == "archives.push")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(pushes.len(), 1, "AEGIS ADR-149 C2: one push");
    assert_eq!(pushes[0]["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(
        answer.commit_sha.as_deref(),
        Some("7b0b0b0b-0000-4000-8000-000000000005"),
        "AEGIS ADR-149 C2: the push does not answer its job id: {answer:?}"
    );
    assert_eq!(
        answer.git_ref, "https://github.com/100monkeys-ai/aegis-platform-deployment.git",
        "the remote rides `ref`"
    );
    assert_eq!(answer.branch, "queued", "whether it queued rides `branch`");
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

#[tokio::test]
async fn a_tree_named_and_not_materialized_has_no_files_to_diff_or_write() {
    let fx = fixture_of(|_, _| {}, false).await;
    for action in ["tree_diff", "tree_write"] {
        let answer = answered(run_action(&fx, action, Some("carbon-forge: the task"))).await;
        assert_eq!(
            answer.sentence.as_deref(),
            Some("this run holds no tree"),
            "AEGIS ADR-149 C2: {action} of a run holding no volume: {answer:?}"
        );
    }
    let answer = fx
        .service
        .run_repository_action(&fx.tenant, fx.run, None, "tree_unknown", None)
        .await;
    assert!(
        matches!(&answer, Ok(a) if a.sentence.is_some()) || answer.is_err(),
        "an unknown tree action landed: {answer:?}"
    );
    assert!(
        !fx.calls().iter().any(|(t, _)| t == "lanes.land"),
        "AEGIS ADR-149 C1: an unknown tree action reached the landing"
    );
}

// ===========================================================================
// AEGIS ADR-149 C2: the deploy run on the remote is waited for
// ===========================================================================

/// The refusal of a JSON `message` the wait cannot read (AEGIS ADR-149
/// Update `deploy-wait-arguments-2026-10-17`).
const DEPLOY_WAIT_ARGUMENTS: &str = "archive_deploy_wait takes a cut name, or a JSON object {\"cut\": ..., \"timeout_seconds\": ..., \"no_run_grace_seconds\": ...}; nothing was waited for";

/// One GitHub Actions run of the pushed tag's commit, as
/// `archives.deploy_status` answers it.
fn deploy_run(id: u64, name: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "id": id,
        "name": name,
        "status": status,
        "conclusion": conclusion,
        "html_url": format!("https://github.com/100monkeys-ai/aegis-platform-deployment/actions/runs/{id}")
    })
}

/// A fixture whose `archives.deploy_status` answers `runs` and names no
/// `missing`.
async fn deploy_status_answering(runs: Value) -> Fixture {
    deploy_status_whole(json!({
        "tree": TREE_PATH,
        "cut": "v1.2",
        "commit_sha1": "0123456789abcdef0123456789abcdef01234567",
        "runs": runs
    }))
    .await
}

/// A fixture whose `archives.deploy_status` answers `whole`.
async fn deploy_status_whole(whole: Value) -> Fixture {
    fixture_of(
        move |_, answers| {
            answers.insert("archives.deploy_status".to_string(), Answer::Result(whole));
        },
        false,
    )
    .await
}

fn deploy_status_calls(fx: &Fixture) -> Vec<Value> {
    fx.calls()
        .into_iter()
        .filter(|(t, _)| t == "archives.deploy_status")
        .map(|(_, a)| a)
        .collect()
}

#[test]
fn archive_deploy_wait_is_an_action_naming_the_tree_that_touches_nothing() {
    let wait = ActionName::from_literal("archive_deploy_wait")
        .unwrap_or_else(|e| panic!("AEGIS ADR-149 C2: archive_deploy_wait is not an action: {e}"));
    assert_eq!(wait.as_str(), "archive_deploy_wait");
    assert!(ActionName::ALL.contains(&wait));
    assert!(
        !wait.touches_the_world(),
        "AEGIS ADR-149 C2: the deploy wait reads; it waits at no gate"
    );
    assert_eq!(
        format!("{:?}", wait.needs()),
        "RunTreeRef",
        "AEGIS ADR-149 C2: archive_deploy_wait needs only the tree's name"
    );
    let no_args = HashMap::new();
    let cut = HashMap::from([("cut".to_string(), "v1.2".to_string())]);
    let all = HashMap::from([
        ("cut".to_string(), "v1.2".to_string()),
        ("timeout_seconds".to_string(), "600".to_string()),
        ("no_run_grace_seconds".to_string(), "60".to_string()),
    ]);
    assert!(
        wait.check_args(&no_args).is_err()
            && wait.check_args(&cut).is_ok()
            && wait.check_args(&all).is_ok(),
        "AEGIS ADR-149 C2: archive_deploy_wait requires its cut and may name its two waits"
    );
}

#[tokio::test]
async fn archive_deploy_wait_answers_success_when_every_run_of_the_commit_concluded_success() {
    let fx = deploy_status_answering(json!([
        deploy_run(9001, "deploy", "completed", Some("success")),
        deploy_run(9002, "smoke", "completed", Some("success")),
    ]))
    .await;
    let answer = answered(run_action(&fx, "archive_deploy_wait", Some("v1.2"))).await;
    assert_eq!(
        answer.sentence, None,
        "AEGIS ADR-149 C2: a deploy whose every run succeeded was refused: {answer:?}"
    );
    let calls = deploy_status_calls(&fx);
    assert_eq!(
        calls.len(),
        1,
        "AEGIS ADR-149 C2: the wait did not read archives.deploy_status once: {:?}",
        fx.calls().into_iter().map(|(t, _)| t).collect::<Vec<_>>()
    );
    assert_eq!(calls[0]["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(calls[0]["cut"].as_str(), Some("v1.2"));
    assert_eq!(
        answer.commit_sha.as_deref(),
        Some("9001"),
        "the run id rides `commit_sha`: {answer:?}"
    );
    assert_eq!(answer.branch, "success", "the conclusion rides `branch`");
    assert_eq!(
        answer.git_ref,
        "https://github.com/100monkeys-ai/aegis-platform-deployment/actions/runs/9001",
        "the run's html_url rides `ref`"
    );
    let whole: Value =
        serde_json::from_str(answer.diff.as_deref().unwrap_or("null")).unwrap_or_default();
    assert_eq!(
        whole["runs"].as_array().map(Vec::len),
        Some(2),
        "the whole answer rides `diff`: {answer:?}"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

#[tokio::test]
async fn archive_deploy_wait_refuses_naming_the_first_failed_runs_name_and_html_url() {
    let fx = deploy_status_answering(json!([
        deploy_run(9001, "build", "completed", Some("success")),
        deploy_run(9002, "deploy", "completed", Some("failure")),
        deploy_run(9003, "smoke", "completed", Some("cancelled")),
    ]))
    .await;
    let answer = answered(run_action(&fx, "archive_deploy_wait", Some("v1.2"))).await;
    let sentence = answer.sentence.clone().unwrap_or_default();
    assert!(
        sentence.contains("deploy")
            && sentence.contains(
                "https://github.com/100monkeys-ai/aegis-platform-deployment/actions/runs/9002"
            ),
        "AEGIS ADR-149 C2: a failed deploy run was not refused by its name and html_url: {answer:?}"
    );
    assert_eq!(answer.commit_sha.as_deref(), Some("9002"), "{answer:?}");
    assert_eq!(answer.branch, "failure", "{answer:?}");
}

#[tokio::test]
async fn archive_deploy_wait_with_no_run_after_its_grace_answers_no_run() {
    let fx = deploy_status_answering(json!("none")).await;
    let answer = answered(run_action(
        &fx,
        "archive_deploy_wait",
        Some(r#"{"cut": "v1.2", "no_run_grace_seconds": 0}"#),
    ))
    .await;
    assert_eq!(
        (answer.sentence.as_deref(), answer.branch.as_str()),
        (None, "no_run"),
        "AEGIS ADR-149 C2: a remote with no run after the grace is not answered no_run: {answer:?}"
    );
    assert_eq!(deploy_status_calls(&fx)[0]["cut"].as_str(), Some("v1.2"));
}

#[tokio::test]
async fn archive_deploy_wait_refuses_a_run_not_concluded_by_its_timeout() {
    let fx =
        deploy_status_answering(json!([deploy_run(9001, "deploy", "in_progress", None)])).await;
    let answer = answered(run_action(
        &fx,
        "archive_deploy_wait",
        Some(r#"{"cut": "v1.2", "timeout_seconds": 0}"#),
    ))
    .await;
    let sentence = answer.sentence.clone().unwrap_or_default();
    assert!(
        sentence.contains("deploy")
            && sentence.contains(
                "https://github.com/100monkeys-ai/aegis-platform-deployment/actions/runs/9001"
            ),
        "AEGIS ADR-149 C2: a run unconcluded at the timeout was not refused by its name and html_url: {answer:?}"
    );
}

/// ITEM-688: a workflow the push should run and that has no run is in
/// `missing` only; the runs that did succeed are not the whole deploy.
#[tokio::test]
async fn archive_deploy_wait_refuses_a_workflow_that_has_not_reported_by_its_timeout() {
    let fx = deploy_status_whole(json!({
        "cut": "v1.2",
        "summary": "incomplete",
        "runs": [deploy_run(9001, "ci", "completed", Some("success"))],
        "missing": ["publish-site"]
    }))
    .await;
    let answer = answered(run_action(
        &fx,
        "archive_deploy_wait",
        Some(r#"{"cut": "v1.2", "timeout_seconds": 0}"#),
    ))
    .await;
    assert!(
        answer
            .sentence
            .as_deref()
            .is_some_and(|s| s.contains("publish-site")),
        "a deploy with a workflow that never reported was not refused by its name: {answer:?}"
    );
    assert_eq!(answer.branch, "timed_out", "{answer:?}");
}

#[tokio::test]
async fn archive_deploy_wait_refuses_a_json_message_it_cannot_read_and_waits_for_nothing() {
    let fx = deploy_status_answering(json!([])).await;
    for message in [r#"{"timeout_seconds": 5}"#, r#"{"cut": "v1.2""#] {
        let answer = answered(run_action(&fx, "archive_deploy_wait", Some(message))).await;
        assert_eq!(
            answer.sentence.as_deref(),
            Some(DEPLOY_WAIT_ARGUMENTS),
            "AEGIS ADR-149 deploy-wait-arguments-2026-10-17: the message {message} was not refused: {answer:?}"
        );
    }
    assert!(
        deploy_status_calls(&fx).is_empty(),
        "AEGIS ADR-149: a message without its cut was waited for"
    );
}

// ===========================================================================
// Carbon Forge ADR-0228 D2, D5: a run raises an alert into its workspace
// ===========================================================================

/// The refusal of an alert step whose arguments do not read, as
/// `trees.rs` words it; nothing is sent to Carbon Forge.
const ALERT_ARGUMENTS: &str = "alert_raise takes source, severity, subject and dedupe_key, and optionally link and details (a JSON object); alert_resolve takes source and dedupe_key; alert_heartbeat takes source; nothing was sent";

/// Carbon Forge's answer to a first raise (`catalog-alerts.ts`,
/// `alerts.server.ts` `raiseToolCore`): the outcome and the alert.
fn alert_answer(result: &str, key: &str) -> Answer {
    Answer::Result(json!({
        "result": result,
        "alert": {
            "id": "a1e47000-0000-4000-8000-000000000001",
            "key": key,
            "state": if result == "resolved" { "resolved" } else { "open" },
            "severity": "high",
            "subject": "The nightly deploy failed",
            "source": "aegis",
            "dedupe_key": "deploy:main",
            "count": 1
        }
    }))
}

fn alert_calls(fx: &Fixture, tool: &str) -> Vec<Value> {
    fx.calls()
        .into_iter()
        .filter(|(t, _)| t == tool)
        .map(|(_, a)| a)
        .collect()
}

#[test]
fn the_alert_actions_name_the_tree_touch_no_world_and_reach_only_their_tool() {
    use aegis_orchestrator_core::domain::execution_token::action_tools;
    for (literal, tool) in [
        ("alert_raise", "alerts.raise"),
        ("alert_resolve", "alerts.resolve"),
        ("alert_heartbeat", "alerts.heartbeat"),
    ] {
        let action = ActionName::from_literal(literal).unwrap_or_else(|e| {
            panic!("Carbon Forge ADR-0228 D5: {literal} is not an action: {e}")
        });
        assert_eq!(action.as_str(), literal);
        assert!(
            ActionName::ALL.contains(&action),
            "{literal} is missing from ActionName::ALL"
        );
        // An alert says something is wrong: it never waits for a person's
        // approval before it is raised.
        assert!(
            !action.touches_the_world(),
            "Carbon Forge ADR-0228: {literal} waits at the approval gate"
        );
        // The workspace an alert is raised into is the run's tree's, and the
        // call rides the run's execution token, narrowed to that workspace.
        assert_eq!(format!("{:?}", action.needs()), "RunTreeRef", "{literal}");
        assert_eq!(
            action_tools(action),
            &[tool],
            "Carbon Forge ADR-0228 D2: {literal}'s execution token reaches {tool} and nothing else"
        );
    }
    let args = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let raise = ActionName::from_literal("alert_raise").unwrap();
    let full = args(&[
        ("source", "aegis"),
        ("severity", "high"),
        ("subject", "The nightly deploy failed"),
        ("dedupe_key", "deploy:main"),
        ("link", "https://example.test/runs/1"),
        ("details", "{\"run\": 1}"),
    ]);
    assert!(raise.check_args(&full).is_ok());
    assert!(
        raise
            .check_args(&args(&[("source", "aegis"), ("severity", "high")]))
            .is_err(),
        "alert_raise requires its subject and dedupe_key"
    );
    let resolve = ActionName::from_literal("alert_resolve").unwrap();
    assert!(resolve
        .check_args(&args(&[("source", "aegis"), ("dedupe_key", "deploy:main")]))
        .is_ok());
    assert!(
        resolve.check_args(&full).is_err(),
        "alert_resolve takes no severity, subject, link or details"
    );
    let heartbeat = ActionName::from_literal("alert_heartbeat").unwrap();
    assert!(heartbeat.check_args(&args(&[("source", "aegis")])).is_ok());
    assert!(heartbeat.check_args(&args(&[])).is_err());
    assert!(
        heartbeat
            .check_args(&args(&[("source", "aegis"), ("dedupe_key", "deploy:main")]))
            .is_err(),
        "alert_heartbeat takes its source alone"
    );
}

#[tokio::test]
async fn alert_raise_raises_into_the_runs_workspace_with_the_runs_execution_token() {
    // Given: the state's arguments, carried as the step's message, a JSON
    // object of strings as the worker sends it.
    let fx = fixture_answering(|_, answers| {
        answers.insert(
            "alerts.raise".to_string(),
            alert_answer("raised", "ALERT-7"),
        );
    })
    .await;
    let message = r#"{"source": "aegis", "severity": "high", "subject": "The nightly deploy failed", "dedupe_key": "deploy:main", "link": "https://example.test/runs/1", "details": "{\"run\": 1, \"stage\": \"deploy\"}"}"#;
    let answer = answered(run_action(&fx, "alert_raise", Some(message))).await;

    assert_eq!(
        answer.sentence, None,
        "Carbon Forge ADR-0228 D5: {answer:?}"
    );
    let raises = alert_calls(&fx, "alerts.raise");
    assert_eq!(raises.len(), 1, "one raise: {:?}", fx.calls());
    let sent = &raises[0];
    assert_eq!(sent["source"].as_str(), Some("aegis"));
    assert_eq!(sent["severity"].as_str(), Some("high"));
    assert_eq!(sent["subject"].as_str(), Some("The nightly deploy failed"));
    assert_eq!(sent["dedupe_key"].as_str(), Some("deploy:main"));
    assert_eq!(sent["link"].as_str(), Some("https://example.test/runs/1"));
    assert_eq!(
        sent["details"],
        json!({ "run": 1, "stage": "deploy" }),
        "details are sent as the JSON object they spell, never as a string"
    );
    assert_eq!(
        (answer.git_ref.as_str(), answer.branch.as_str()),
        ("ALERT-7", "raised"),
        "the alert's key rides `ref` and the outcome `branch`: {answer:?}"
    );
    assert!(
        answer
            .diff
            .as_deref()
            .is_some_and(|d| d.contains("ALERT-7")),
        "Carbon Forge's whole answer rides `diff`: {answer:?}"
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

#[tokio::test]
async fn alert_raise_sends_no_link_or_details_it_was_not_given() {
    let fx = fixture_answering(|_, answers| {
        answers.insert(
            "alerts.raise".to_string(),
            alert_answer("repeated", "ALERT-7"),
        );
    })
    .await;
    let message =
        r#"{"source": "aegis", "severity": "critical", "subject": "Down", "dedupe_key": "up"}"#;
    let answer = answered(run_action(&fx, "alert_raise", Some(message))).await;
    assert_eq!(answer.branch, "repeated", "{answer:?}");
    let sent = &alert_calls(&fx, "alerts.raise")[0];
    assert!(
        sent.get("link").is_none() && sent.get("details").is_none(),
        "an argument the state does not set is not sent: {sent}"
    );
}

#[tokio::test]
async fn alert_resolve_resolves_by_source_and_key_and_answers_not_open_as_an_outcome() {
    let fx = fixture_answering(|_, answers| {
        answers.insert(
            "alerts.resolve".to_string(),
            Answer::Result(json!({ "result": "not_open" })),
        );
    })
    .await;
    let message = r#"{"source": "aegis", "dedupe_key": "deploy:main"}"#;
    let answer = answered(run_action(&fx, "alert_resolve", Some(message))).await;
    // Nothing open is an outcome, not a failure: a run that resolves after
    // every success resolves nothing most days.
    assert_eq!(answer.sentence, None, "{answer:?}");
    assert_eq!(answer.branch, "not_open", "{answer:?}");
    let sent = alert_calls(&fx, "alerts.resolve");
    assert_eq!(
        sent,
        vec![json!({ "workspace": WORKSPACE, "source": "aegis", "dedupe_key": "deploy:main" })]
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

/// Carbon Forge's answer to a heartbeat (`catalog-alerts.ts`).
fn heartbeat_answer() -> Answer {
    Answer::Result(json!({ "ok": true, "last_call_at": "2026-12-31T20:00:00.000Z" }))
}

/// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W6: a heartbeat says
/// that its source is alive, in the workspace of the run's tree.
#[tokio::test]
async fn alert_heartbeat_beats_for_its_source_in_the_runs_workspace() {
    let fx = fixture_answering(|_, answers| {
        answers.insert("alerts.heartbeat".to_string(), heartbeat_answer());
    })
    .await;
    let answer = answered(run_action(
        &fx,
        "alert_heartbeat",
        Some(r#"{"source": "aegis"}"#),
    ))
    .await;
    assert_eq!(answer.sentence, None, "{answer:?}");
    assert!(
        answer
            .diff
            .as_deref()
            .is_some_and(|d| d.contains("last_call_at")),
        "Carbon Forge's whole answer rides `diff`: {answer:?}"
    );
    assert_eq!(
        alert_calls(&fx, "alerts.heartbeat"),
        vec![json!({ "workspace": WORKSPACE, "source": "aegis" })]
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();
}

/// The same Update, W1, W6: the alert steps of a run that names a workspace
/// and no tree are sent in that workspace with the run's token, whatever
/// workspace their arguments name. The run still holds no tree.
#[tokio::test]
async fn the_alert_steps_of_a_run_without_a_tree_are_sent_in_the_workspace_it_names() {
    let fx = fixture_answering(|_, answers| {
        answers.insert(
            "alerts.raise".to_string(),
            alert_answer("raised", "ALERT-7"),
        );
        answers.insert(
            "alerts.resolve".to_string(),
            alert_answer("resolved", "ALERT-7"),
        );
        answers.insert("alerts.heartbeat".to_string(), heartbeat_answer());
    })
    .await;
    without_a_tree(&fx, Some(WORKSPACE)).await;
    for (action, message, outcome) in [
        (
            "alert_raise",
            r#"{"source": "aegis", "severity": "high", "subject": "x", "dedupe_key": "k", "workspace": "another"}"#,
            "raised",
        ),
        (
            "alert_resolve",
            r#"{"source": "aegis", "dedupe_key": "k", "workspace": "another"}"#,
            "resolved",
        ),
        (
            "alert_heartbeat",
            r#"{"source": "aegis", "workspace": "another"}"#,
            "",
        ),
    ] {
        let answer = answered(run_action(&fx, action, Some(message))).await;
        assert_eq!(answer.sentence, None, "{action}: {answer:?}");
        assert_eq!(answer.branch, outcome, "{action}: {answer:?}");
    }
    let tools: Vec<String> = fx.calls().into_iter().map(|(tool, _)| tool).collect();
    assert_eq!(
        tools,
        vec!["alerts.raise", "alerts.resolve", "alerts.heartbeat"]
    );
    fx.assert_each_call_is_the_persons_in_the_workspace();

    let answer = answered(run_action(&fx, "tree_diff", None)).await;
    let sentence = answer.sentence.unwrap_or_default();
    assert!(sentence.contains("holds no tree"), "{sentence}");
}

/// `fx`'s run as a start naming no tree records it, naming the Carbon Forge
/// workspace `workspace` or none.
async fn without_a_tree(fx: &Fixture, workspace: Option<&str>) {
    let mut execution = fx
        .executions
        .find_by_id_for_tenant(&fx.tenant, ExecutionId(fx.run))
        .await
        .unwrap()
        .expect("the run is recorded");
    let input = execution.input.as_object_mut().unwrap();
    input.remove("trees");
    if let Some(workspace) = workspace {
        input.insert(
            "carbon_forge".to_string(),
            json!({ "workspace": workspace }),
        );
    }
    fx.executions
        .save_for_tenant(&fx.tenant, &execution)
        .await
        .unwrap();
}

/// A release stands beside the trunk, so the files of a run on one are not
/// written over it: nothing is stored and no lane is made.
#[tokio::test]
async fn tree_write_of_a_run_on_a_release_writes_nothing() {
    let fx = fixture().await;
    let mut execution = fx
        .executions
        .find_by_id_for_tenant(&fx.tenant, ExecutionId(fx.run))
        .await
        .unwrap()
        .expect("the run is recorded");
    let tree = execution.input["trees"][0].as_object_mut().unwrap();
    tree.remove("revision");
    tree.insert("release".to_string(), json!(3));
    fx.executions
        .save_for_tenant(&fx.tenant, &execution)
        .await
        .unwrap();
    let answer = answered(run_action(
        &fx,
        "tree_write",
        Some("carbon-forge: the task"),
    ))
    .await;
    let sentence = answer.sentence.unwrap_or_default();
    assert!(sentence.contains("release 3"), "{sentence}");
    assert!(fx.calls().is_empty(), "{:?}", fx.calls());
}

/// zaru ITEM-2566: a step on a tree in a run whose start named none is told
/// what the start names, and an alert step that a workspace is enough.
#[tokio::test]
async fn a_step_of_a_run_that_named_no_tree_is_told_what_its_start_names() {
    use aegis_orchestrator_core::domain::run_tree::TREES_SHAPE;
    let fx = fixture().await;
    without_a_tree(&fx, None).await;
    let answer = answered(run_action(&fx, "tree_diff", None)).await;
    let sentence = answer.sentence.unwrap_or_default();
    assert!(
        sentence.contains("holds no tree") && sentence.contains(TREES_SHAPE),
        "{sentence}"
    );
    for (action, message) in [
        (
            "alert_resolve",
            r#"{"source": "aegis", "dedupe_key": "deploy:main"}"#,
        ),
        ("alert_heartbeat", r#"{"source": "aegis"}"#),
    ] {
        let answer = answered(run_action(&fx, action, Some(message))).await;
        let sentence = answer.sentence.unwrap_or_default();
        for named in [
            TREES_SHAPE,
            "`carbon_forge`, {workspace}",
            "`spec.carbon_forge.workspace`",
        ] {
            assert!(sentence.contains(named), "{action}: {sentence}");
        }
    }
    assert!(fx.calls().is_empty(), "{:?}", fx.calls());
}

#[tokio::test]
async fn a_refused_raise_answers_carbon_forges_own_sentence() {
    // Carbon Forge refuses an execution whose attestation did not verify
    // (ADR-0228 D2, `alert-auth.ts` `grantCallRefusal`); the step fails
    // with that sentence, so its on_failure transition takes it.
    let sentence = "alerts.raise from an AEGIS execution needs an execution token whose attestation verified; this one's did not.";
    let fx = fixture_answering(|_, answers| {
        answers.insert(
            "alerts.raise".to_string(),
            Answer::RemoteError(sentence.to_string()),
        );
    })
    .await;
    let message = r#"{"source": "aegis", "severity": "high", "subject": "x", "dedupe_key": "k"}"#;
    let answer = answered(run_action(&fx, "alert_raise", Some(message))).await;
    assert_eq!(answer.sentence.as_deref(), Some(sentence), "{answer:?}");
}

#[tokio::test]
async fn an_alert_step_whose_arguments_do_not_read_sends_nothing() {
    let fx = fixture().await;
    for (action, message) in [
        ("alert_raise", None),
        ("alert_raise", Some("deploy failed")),
        (
            "alert_raise",
            Some(r#"{"source": "aegis", "severity": "high"}"#),
        ),
        (
            "alert_raise",
            Some(
                r#"{"source": "aegis", "severity": "high", "subject": "x", "dedupe_key": "k", "details": "not json"}"#,
            ),
        ),
        ("alert_resolve", Some(r#"{"source": "aegis"}"#)),
        ("alert_heartbeat", None),
        ("alert_heartbeat", Some(r#"{"source": " "}"#)),
    ] {
        let answer = answered(run_action(&fx, action, message)).await;
        assert_eq!(
            answer.sentence.as_deref(),
            Some(ALERT_ARGUMENTS),
            "{action} {message:?} was not refused: {answer:?}"
        );
    }
    assert!(
        fx.calls().is_empty(),
        "an alert step that did not read was sent"
    );
}
