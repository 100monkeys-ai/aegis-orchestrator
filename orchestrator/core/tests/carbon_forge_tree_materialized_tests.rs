// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A carbon-forge run's tree, materialized before its first agent (AEGIS ADR-147 C4)
//!
//! AEGIS ADR-147 (Proposed, page revision 55541) C4: `trees.materialize`
//! puts the named revision into the run's volume `tree`, mounted at
//! `/workspace`, before the first agent; each file is verified against its
//! SHA-256, and the run's record quotes the blob refs. The start is given
//! its tree service as it is given its repositories (`set_repositories`):
//! the interpreter's tool invocation service, which reaches Carbon Forge
//! through the SEAL gateway with the person's credential for the binding
//! the run's `contexts` chose (AEGIS ADR-132 H1 to H8). Here that gateway
//! is the loopback one of `carbon_forge_support`, answering the recorded
//! `trees.materialize` and `blobs.get` of Carbon Forge at `76d62e5`.
//!
//! Until the start can be given a tree service this file does not compile:
//! its red is `no method named set_trees found for struct
//! StandardStartWorkflowExecutionUseCase`, the assertion that no start can
//! materialize a tree.
//!
//! | Clause | Test |
//! |---|---|
//! | C4: the revision, verified, before ANALYZE | `a_run_reaches_analyze_with_its_tree_materialized_from_the_recorded_revision` |
//! | C4: a blob that does not hash to its entry | `a_blob_that_does_not_hash_to_its_entry_refuses_the_start` |
//! | ADR-147 Update `execution-token-2026-10-17` X2, X3: minted with the binding before the tree, carrying its calls | `execution_token_is_minted_with_the_binding_before_the_tree_and_carries_its_calls` |
//! | X2: a refused mint refuses the run, which is left not active and never started | `execution_token_refused_mint_leaves_no_run_active_and_starts_nothing` |
//! | X4: the terminal event revokes the child and deletes its secret | `execution_token_terminal_event_revokes_the_child_and_deletes_its_secret` |
//! | X3: the child's secret is in no record or event | `execution_token_secret_is_in_no_serialized_execution_record_or_event` |
//! | Carbon Forge ADR-0222: the mint sends no `workflow` argument | `execution_token_mint_sends_no_workflow_argument` |
//! | ADR-167 D12: carbon-tree-check's `tool_call` verdict on its lane, with the run's token | `carbon_tree_check_approves_its_lane_at_its_composition_with_the_runs_token` |
//! | ADR-167 D12 (Update of 2026-12-21): a `cut.prepared` run is minted for its candidate, attested | `a_cut_prepared_run_is_minted_for_its_candidate_with_an_attestation_naming_it` |
//! | the same: no other event's run names a candidate | `a_run_of_any_other_event_is_minted_for_no_candidate` |
//! | the same: a run not on its candidate's revision is refused before the mint | `a_cut_prepared_run_on_a_revision_its_candidate_does_not_hold_is_refused_before_any_mint` |
//! | C4 with Carbon SCM R3.32 (ITEM-1112): each submodule link's files, at the commit the tree pins | `a_runs_tree_holds_each_submodules_files_at_the_commit_its_tree_pins` |
//! | ADR-147 Update `issuer-mint-2026-12-22`: a workload-started run's token is granted to the issuer, and the run materializes its tree | `a_workload_started_run_mints_and_materializes_its_tree` |
//! | the same: a refused grant refuses the run with Carbon Forge's sentence | `a_refused_grant_refuses_the_workload_started_run_with_carbon_forges_sentence` |
//! | the same: a run naming no dispatched pipeline run is refused before any grant | `a_workload_started_run_naming_no_dispatched_pipeline_run_is_refused_before_any_grant` |
//! | the same, X4: the granted token revokes itself at the run's end | `a_workload_started_runs_token_revokes_itself_at_the_end` |
//! | ADR-147 Update `run-without-a-tree-2026-12-31` W2 to W4: a run naming a workspace and no tree is minted for that workspace and its manifest's tools, attested | `a_run_naming_a_workspace_and_no_tree_is_minted_for_it_and_its_manifests_tools` |
//! | the same, W5: a revision run that alerts is attested by its tree and its own lane | `a_revision_run_that_alerts_is_attested_with_no_composition` |
//! | Carbon SCM R12.11a: every page of a run on a release is read at that release | `a_run_on_a_release_reads_every_page_of_the_tree_at_that_release` |
//! | the same: a page of another release, of another manifest or of a candidate refuses the run | `a_page_that_is_not_the_runs_release_refuses_it` |
//! | ADR-167 D12, Update of 2026-12-22 (CLAUSE-1199): an attestation sent to `tokens.mint_execution` with a person's binding names no `pipeline_run` | `a_person_binding_mint_attestation_names_no_pipeline_run` |

mod carbon_forge_support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::ports::{StartWorkflowParams, WorkflowEnginePort};
use aegis_orchestrator_core::application::start_workflow_execution::{
    StandardStartWorkflowExecutionUseCase, StartWorkflowExecutionRequest,
    StartWorkflowExecutionUseCase,
};
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition;
use aegis_orchestrator_core::application::tool_approval_service::ToolApprovalService;
use aegis_orchestrator_core::application::tool_invocation_service::{
    LinkFailure, LinkedBlobReader, TreeLinks,
};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::fsal::AegisFSAL;
use aegis_orchestrator_core::domain::repository::{
    VolumeRepository, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::shared_kernel::{TenantId, VolumeId};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryVolumeRepository, InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

use carbon_forge_support::*;

/// Records the input and the blackboard each workflow start hands Temporal.
#[derive(Default)]
struct RecordingEngine {
    inputs: Mutex<Vec<HashMap<String, Value>>>,
    blackboards: Mutex<Vec<Option<HashMap<String, Value>>>>,
}

#[async_trait]
impl WorkflowEnginePort for RecordingEngine {
    async fn register_workflow(&self, _def: &TemporalWorkflowDefinition) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(&self, params: StartWorkflowParams<'_>) -> anyhow::Result<String> {
        self.inputs.lock().unwrap().push(params.input.clone());
        self.blackboards
            .lock()
            .unwrap()
            .push(params.blackboard.clone());
        Ok("recorded-run-id".to_string())
    }
}

/// carbon-forge's start, its schema closed to all but `task`: the schema
/// never sees `trees` or `contexts`, which are the platform's.
fn workflow() -> aegis_orchestrator_core::domain::workflow::Workflow {
    workflow_named("carbon-forge-start")
}

/// [`workflow`] under the name `name`.
fn workflow_named(name: &str) -> aegis_orchestrator_core::domain::workflow::Workflow {
    WorkflowParser::parse_yaml(&format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: {name}
  input_schema:
    type: object
    required: [task]
    additionalProperties: false
    properties:
      task: {{ type: string }}
spec:
  initial_state: ANALYZE
  states:
    ANALYZE:
      kind: ContainerRun
      name: read-tree
      image: "alpine:3.20"
      command: ["cat", "/workspace/tree/README.md"]
      volumes:
        - name: tree
          mount_path: /workspace/tree
          read_only: true
      transitions: []
"#
    ))
    .unwrap()
}

struct Started {
    answer: anyhow::Result<String>,
    service:
        Arc<aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService>,
    binding: Arc<OneBinding>,
    event_bus: Arc<EventBus>,
    events: aegis_orchestrator_core::infrastructure::event_bus::EventReceiver,
    temporal: Vec<HashMap<String, Value>>,
    blackboards: Vec<Option<HashMap<String, Value>>>,
    calls: Arc<
        Mutex<Vec<aegis_orchestrator_core::infrastructure::seal_gateway_proto::InvokeToolRequest>>,
    >,
    executions: Arc<InMemoryWorkflowExecutionRepository>,
    volumes: Arc<InMemoryVolumeRepository>,
    tenant: TenantId,
    _shutdown: tokio::sync::oneshot::Sender<()>,
    _dirs: tempfile::TempDir,
}

/// Start carbon-forge on `TREE_PATH` at `REVISION`, Carbon Forge answering
/// `blobs.get` with `bytes`.
async fn start(bytes: &str) -> Started {
    start_answering(bytes, |_| {}).await
}

/// [`start`], Carbon Forge's answers changed by `answers`.
async fn start_answering(
    bytes: &str,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
) -> Started {
    start_workflow_answering(workflow(), bytes, answers).await
}

/// [`start_answering`] for the workflow `workflow`.
async fn start_workflow_answering(
    workflow: aegis_orchestrator_core::domain::workflow::Workflow,
    bytes: &str,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
) -> Started {
    start_naming(
        workflow,
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "revision": REVISION }),
        bytes,
        answers,
    )
    .await
}

/// [`start_workflow_answering`], the start naming its tree as `tree`.
async fn start_naming(
    workflow: aegis_orchestrator_core::domain::workflow::Workflow,
    tree: Value,
    bytes: &str,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
) -> Started {
    start_naming_with(
        workflow,
        tree,
        json!({ "task": "the task" }),
        bytes,
        answers,
    )
    .await
}

/// [`start_naming`], the start's own input `input` beside its `trees` and
/// `contexts`.
async fn start_naming_with(
    workflow: aegis_orchestrator_core::domain::workflow::Workflow,
    tree: Value,
    input: Value,
    bytes: &str,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
) -> Started {
    start_naming_as(workflow, tree, input, bytes, answers, Starter::Person).await
}

/// Who starts a run in these tests.
enum Starter {
    /// The run's person, `PERSON`, the run's `contexts` choosing their
    /// Carbon Forge binding `BINDING`.
    Person,
    /// A workload (AEGIS ADR-164 W6), `WORKLOAD`: no person, and a run
    /// whose profile names no Carbon Forge connection, so its `contexts`
    /// choose none. The node's tree server is the Carbon Forge deployment
    /// at `origin`.
    Workload { origin: String },
    /// The run's person, on a node that reads a listing's links through
    /// these.
    Linked(TreeLinks),
}

/// [`start_naming_with`], the run started by `starter`. A `tree` of `null`
/// names none.
async fn start_naming_as(
    workflow: aegis_orchestrator_core::domain::workflow::Workflow,
    tree: Value,
    input: Value,
    bytes: &str,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
    starter: Starter,
) -> Started {
    let dirs = tempfile::tempdir().unwrap();
    let mut stub = nuclear_notes(uuid::Uuid::nil());
    stub.answers.insert(
        "blobs.get".to_string(),
        Answer::Result(json!({
            "sha256": sha256_hex(README_BEFORE.as_bytes()),
            "byte_size": bytes.len(),
            "offset": 0,
            "length": bytes.len(),
            "eof": true,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes)
        })),
    );
    answers(&mut stub.answers);
    let calls = stub.calls.clone();
    let (url, ca, shutdown) = serve_tls(stub, dirs.path()).await;

    let tenant = TenantId::consumer();
    let event_bus = Arc::new(EventBus::new(256));
    let events = event_bus.subscribe();
    let volumes = Arc::new(InMemoryVolumeRepository::new());
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(
            aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider::new(
                dirs.path().join("fsal"),
            )
            .unwrap(),
        ),
        volumes.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoEvents),
    ));
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let binding = Arc::new(OneBinding::default());
    let service = tool_service_at(
        url,
        &ca,
        fsal,
        Arc::new(InMemorySecurityContextRepository::new()),
        executions.clone(),
        Arc::new(ToolApprovalService::new(
            Arc::new(InMemoryToolApprovalRepository::new()),
            event_bus.clone(),
        )),
        binding.clone(),
        match &starter {
            Starter::Person | Starter::Linked(_) => None,
            Starter::Workload { origin } => Some(origin.clone()),
        },
    );
    if let Starter::Linked(links) = &starter {
        service.set_tree_links(links.clone());
    }

    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let engine = Arc::new(RecordingEngine::default());
    let use_case = StandardStartWorkflowExecutionUseCase::new(
        workflows,
        executions.clone(),
        Arc::new(tokio::sync::RwLock::new(Some(
            engine.clone() as Arc<dyn WorkflowEnginePort>
        ))),
        event_bus.clone(),
    );
    use_case.set_run_contexts(Arc::new(TenantTier));
    // AEGIS ADR-147 C4: the start is given its tree service.
    use_case.set_trees(service.clone());

    // The run's person starts it: the gateway acts for them alone. A
    // workload starts it as itself, with no person mapped (AEGIS ADR-164
    // Updates, 2026-12-17).
    let starter_identity = match &starter {
        Starter::Person | Starter::Linked(_) => {
            aegis_orchestrator_core::domain::iam::UserIdentity {
                sub: PERSON.to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: aegis_orchestrator_core::domain::iam::IdentityKind::ConsumerUser {
                    zaru_tier: aegis_orchestrator_core::domain::iam::ZaruTier::Free,
                    tenant_id: tenant.clone(),
                },
            }
        }
        Starter::Workload { .. } => aegis_orchestrator_core::domain::iam::UserIdentity {
            sub: WORKLOAD.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: aegis_orchestrator_core::domain::iam::IdentityKind::Workload {
                tenant_id: tenant.clone(),
                binding: uuid::Uuid::from_u128(0xb1),
                issuer: uuid::Uuid::from_u128(0x15),
            },
        },
    };
    let answer = use_case
        .start_execution_for_tenant(
            &tenant,
            StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: {
                    let mut input = input;
                    if !tree.is_null() {
                        input["trees"] = json!([tree]);
                    }
                    if !matches!(starter, Starter::Workload { .. }) {
                        input["contexts"] = json!({ SERVER: BINDING });
                    }
                    input
                },
                blackboard: None,
                version: None,
                tenant_id: Some(tenant.clone()),
                security_context_name: None,
                intent: None,
            },
            Some(&starter_identity),
        )
        .await
        .map(|s| s.execution_id);
    let temporal = engine.inputs.lock().unwrap().clone();
    let blackboards = engine.blackboards.lock().unwrap().clone();
    Started {
        answer,
        service,
        binding,
        event_bus,
        events,
        temporal,
        blackboards,
        calls,
        executions,
        volumes,
        tenant,
        _shutdown: shutdown,
        _dirs: dirs,
    }
}

#[tokio::test]
async fn a_run_reaches_analyze_with_its_tree_materialized_from_the_recorded_revision() {
    let started = start(README_BEFORE).await;
    let id = started
        .answer
        .as_ref()
        .unwrap_or_else(|e| panic!("AEGIS ADR-147 C4: the run did not start: {e:#}"));

    assert_eq!(started.temporal.len(), 1, "one start reached Temporal");
    for key in ["trees", "contexts"] {
        assert!(
            !started.temporal[0].contains_key(key),
            "AEGIS ADR-147 C2: Temporal was handed the platform's `{key}`"
        );
    }

    let calls = calls_of(&started.calls);
    let tools: Vec<&str> = calls.iter().map(|(t, _)| t.as_str()).collect();
    let materialized = calls.iter().position(|(t, a)| {
        t == "trees.materialize"
            && a["workspace"].as_str() == Some(WORKSPACE)
            && a["path_or_id"].as_str() == Some(TREE_PATH)
            && a["revision_id"].as_i64() == Some(REVISION)
    });
    let read = calls.iter().position(|(t, a)| {
        t == "blobs.get"
            && a["sha256"].as_str() == Some(sha256_hex(README_BEFORE.as_bytes()).as_str())
    });
    assert!(
        matches!((materialized, read), (Some(m), Some(r)) if m < r),
        "AEGIS ADR-147 C4: the revision was not materialized and its blob read: {tools:?}"
    );

    let run = ExecutionId(uuid::Uuid::parse_str(id).unwrap());
    let persisted = started
        .executions
        .find_by_id_for_tenant(&started.tenant, run)
        .await
        .unwrap()
        .expect("the run was persisted");
    let tree = &persisted.input["trees"][0];
    assert_eq!(tree["workspace"].as_str(), Some(WORKSPACE));
    assert_eq!(tree["path"].as_str(), Some(TREE_PATH));
    assert_eq!(tree["revision"].as_i64(), Some(REVISION));
    assert_eq!(
        tree["blobs"],
        json!([{
            "path": "README.md",
            "sha256": sha256_hex(README_BEFORE.as_bytes()),
            "mode": "100644"
        }]),
        "AEGIS ADR-147 C4: the run's record does not quote the blob refs it materialized"
    );
    let volume = tree["volume_id"]
        .as_str()
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
        .map(VolumeId)
        .unwrap_or_else(|| panic!("AEGIS ADR-147 C4: the run's tree names no volume: {tree}"));
    let volume = started
        .volumes
        .find_by_id(volume)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("AEGIS ADR-147 C4: the run's tree volume does not exist"));
    assert_eq!(
        volume.name, "tree",
        "AEGIS ADR-147 C4: the run's volume is not `tree`"
    );
}

/// A link to a file in the store the node names, and what must appear
/// nowhere but in the request.
const LINK: &str = "https://store.example.com/blob?sig=link-secret";

/// The links read, in order among the listing's pages, each answered with
/// `answer`.
struct Store {
    asked: Arc<Mutex<Vec<String>>>,
    answer: Result<&'static str, LinkFailure>,
}

#[async_trait]
impl LinkedBlobReader for Store {
    async fn read(&self, link: &url::Url, _size: u64) -> Result<Vec<u8>, LinkFailure> {
        self.asked.lock().unwrap().push(link.to_string());
        self.answer.clone().map(|bytes| bytes.as_bytes().to_vec())
    }
}

/// `materialized()` with its one file at `link`.
fn listed_at(link: &str) -> Value {
    let mut tree = materialized();
    tree["entries"][0]["url"] = json!(link);
    tree
}

/// Start a run whose listing is `answers`' and whose node reads links to
/// `store.example.com`, the store answering `answer`: the start, and the
/// links it asked for in `asked`.
async fn start_with_links(
    asked: Arc<Mutex<Vec<String>>>,
    answer: Result<&'static str, LinkFailure>,
    listing: Answer,
) -> Started {
    start_reading(store_links(Arc::new(Store { asked, answer })), listing).await
}

/// The links to `store.example.com`, read by `reader`.
fn store_links(reader: Arc<dyn LinkedBlobReader>) -> TreeLinks {
    TreeLinks::new(&["store.example.com".to_string()], reader).unwrap()
}

/// Start a run whose listing is `listing`'s, on a node that reads its links
/// through `links`.
async fn start_reading(links: TreeLinks, listing: Answer) -> Started {
    start_naming_as(
        workflow(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "revision": REVISION }),
        json!({ "task": "the task" }),
        README_BEFORE,
        |answers| {
            answers.insert("trees.materialize".to_string(), listing);
        },
        Starter::Linked(links),
    )
    .await
}

/// How many files `started` read with `blobs.get`.
fn read_by_call(started: &Started) -> usize {
    calls_of(&started.calls)
        .iter()
        .filter(|(tool, _)| tool == "blobs.get")
        .count()
}

/// AEGIS ADR-147 Update `tree-by-signed-links-2026-12-23`, S1, S4, S6: a file
/// is read from the link its listing gives, with no `blobs.get`, and the
/// link is in no record.
#[tokio::test]
async fn a_tree_is_read_through_its_listings_signed_links() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let listing = Answer::Result(listed_at(LINK));
    let started = start_with_links(asked.clone(), Ok(README_BEFORE), listing).await;
    let run = run_of(&started);
    assert_eq!(*asked.lock().unwrap(), [LINK]);
    assert_eq!(read_by_call(&started), 0);
    let recorded = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run is recorded");
    assert_eq!(
        recorded.input["trees"][0]["blobs"][0]["path"],
        json!("README.md")
    );
    let record = serde_json::to_string(&recorded).unwrap();
    assert!(!record.contains("link-secret"), "{record}");
}

/// The same, S3: a link to a host the node does not name is never asked for.
#[tokio::test]
async fn a_link_to_a_host_the_node_does_not_name_is_not_read() {
    for link in [
        "https://elsewhere.example.com/blob",
        "http://store.example.com/blob",
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let listing = Answer::Result(listed_at(link));
        let started = start_with_links(asked.clone(), Ok(README_BEFORE), listing).await;
        run_of(&started);
        assert!(asked.lock().unwrap().is_empty(), "{link} was read");
        assert_eq!(read_by_call(&started), 1);
    }
}

/// The same, S4: bytes that do not hash to their entry refuse the run.
#[tokio::test]
async fn a_links_bytes_that_do_not_hash_to_their_entry_refuse_the_start() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let listing = Answer::Result(listed_at(LINK));
    let started = start_with_links(asked, Ok("not the README"), listing).await;
    let refusal = started
        .answer
        .as_ref()
        .expect_err("the run started on bytes that are not its tree's");
    let text = refusal.to_string();
    assert!(
        text.contains("README.md") && !text.contains("link-secret"),
        "{text}"
    );
}

/// The same, S5: a link that does not serve costs one `blobs.get`.
#[tokio::test]
async fn a_file_whose_link_does_not_serve_is_read_with_blobs_get() {
    for failure in [
        LinkFailure::NoAnswer,
        LinkFailure::NotTheFile("HTTP 403".to_string()),
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let listing = Answer::Result(listed_at(LINK));
        let started = start_with_links(asked.clone(), Err(failure), listing).await;
        run_of(&started);
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert_eq!(read_by_call(&started), 1);
    }
}

/// A listing of the files `names`, each holding its own name, with a link to
/// it in the store.
fn listed_many(names: &[String]) -> Value {
    let mut tree = materialized();
    let entry = tree["entries"][0].clone();
    tree["entries"] = names
        .iter()
        .map(|name| {
            let mut entry = entry.clone();
            entry["path"] = json!(name);
            entry["size"] = json!(name.len());
            entry["sha256"] = json!(sha256_hex(name.as_bytes()));
            entry["url"] = json!(format!("https://store.example.com/{name}"));
            entry
        })
        .collect();
    tree
}

/// A store that answers each link with the name it ends in, and counts how
/// many it is asked for at once. With a `meeting`, none is answered until so
/// many are asked for together.
#[derive(Default)]
struct Named {
    meeting: Option<tokio::sync::Barrier>,
    now: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl LinkedBlobReader for Named {
    async fn read(&self, link: &url::Url, _size: u64) -> Result<Vec<u8>, LinkFailure> {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.now.fetch_add(1, SeqCst) + 1;
        self.most.fetch_max(now, SeqCst);
        let met = match &self.meeting {
            Some(meeting) => {
                let all = tokio::time::timeout(std::time::Duration::from_secs(5), meeting.wait());
                all.await.is_ok()
            }
            None => {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                true
            }
        };
        self.now.fetch_sub(1, SeqCst);
        if !met {
            return Err(LinkFailure::NoAnswer);
        }
        Ok(link.path().trim_start_matches('/').as_bytes().to_vec())
    }
}

/// zaru ITEM-1781: a tree of thousands of files is copied many files at a
/// time.
#[tokio::test]
async fn a_trees_links_are_read_many_at_once() {
    let names: Vec<String> = (0..32).map(|n| format!("file-{n:02}.md")).collect();
    let store = Arc::new(Named {
        meeting: Some(tokio::sync::Barrier::new(32)),
        ..Named::default()
    });
    let listing = Answer::Result(listed_many(&names));
    let started = start_reading(store_links(store.clone()), listing).await;
    let run = run_of(&started);
    assert_eq!(store.most.load(std::sync::atomic::Ordering::SeqCst), 32);
    assert_eq!(read_by_call(&started), 0);
    let recorded = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run is recorded");
    let written: Vec<&str> = recorded.input["trees"][0]["blobs"]
        .as_array()
        .expect("the tree names its files")
        .iter()
        .filter_map(|blob| blob["path"].as_str())
        .collect();
    assert_eq!(written, names, "the record keeps the tree's order");
}

/// The same: the files read at once never hold more bytes than the node
/// gives them, and a file larger than that is read alone.
#[tokio::test]
async fn the_files_read_at_once_hold_only_so_many_bytes() {
    let names: Vec<String> = ["a.md", "b.md", "longer.md", "c.md", "d.md"]
        .map(str::to_string)
        .to_vec();
    let store = Arc::new(Named::default());
    let links = store_links(store.clone()).at_once(32, 4);
    let started = start_reading(links, Answer::Result(listed_many(&names))).await;
    run_of(&started);
    assert_eq!(store.most.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(read_by_call(&started), 0);
}

/// The same: a link whose time has passed is not asked for. The tree is
/// listed again, and its new link is read.
#[tokio::test]
async fn a_link_past_its_time_is_replaced_by_a_new_listings() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let listed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = listed.clone();
    let listing = Answer::by(move |_| {
        let first = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        let (link, until) = match first {
            true => ("https://store.example.com/old", "2020-01-01T00:00:00.000Z"),
            false => ("https://store.example.com/new", "2999-01-01T00:00:00.000Z"),
        };
        let mut tree = listed_at(link);
        tree["url_expires_at"] = json!(until);
        Answer::Result(tree)
    });
    let started = start_with_links(asked.clone(), Ok(README_BEFORE), listing).await;
    run_of(&started);
    assert_eq!(*asked.lock().unwrap(), ["https://store.example.com/new"]);
    assert_eq!(listed.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(read_by_call(&started), 0);
}

/// The same: a tree whose links are fresh is listed once.
#[tokio::test]
async fn a_tree_with_fresh_links_is_listed_once() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let order = asked.clone();
    let listing = Answer::by(move |args| {
        let page = args["offset"].as_u64().unwrap_or(0);
        order.lock().unwrap().push(format!("page {page}"));
        let mut tree = listed_at(&format!("https://store.example.com/{page}"));
        if page == 0 {
            tree["next_offset"] = json!(1);
        } else {
            tree["entries"][0]["path"] = json!("second.md");
            tree["entries"][0]["sha256"] = json!(sha256_hex(README_AFTER.as_bytes()));
        }
        Answer::Result(tree)
    });
    // The second file's bytes are the first's, so the start is refused;
    // only the order is asked about.
    start_with_links(asked.clone(), Ok(README_BEFORE), listing).await;
    assert_eq!(
        *asked.lock().unwrap(),
        [
            "page 0",
            "page 1",
            "https://store.example.com/0",
            "https://store.example.com/1",
        ]
    );
}

/// zaru ITEM-1870: the files are read several at once, and the run's record
/// names each in the tree's order.
#[tokio::test]
async fn a_trees_files_are_read_several_at_once() {
    let paths = ["a.md", "b/c.md", "b/d.md", "e.md"];
    let two = Arc::new(tokio::sync::Barrier::new(2));
    let started = start_answering(README_BEFORE, move |answers| {
        let mut tree = materialized();
        let entry = tree["entries"][0].clone();
        tree["entries"] = paths
            .iter()
            .map(|path| {
                let mut entry = entry.clone();
                entry["path"] = json!(path);
                entry
            })
            .collect();
        answers.insert("trees.materialize".to_string(), Answer::Result(tree));
        answers.insert(
            "blobs.get".to_string(),
            Answer::Together(two, Box::new(Answer::Result(blob_part(README_BEFORE)))),
        );
    })
    .await;

    let run = run_of(&started);
    let recorded = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run is recorded");
    let written: Vec<&str> = recorded.input["trees"][0]["blobs"]
        .as_array()
        .expect("the tree names its files")
        .iter()
        .filter_map(|blob| blob["path"].as_str())
        .collect();
    assert_eq!(written, paths);
}

/// zaru ITEM-1781: a tree is read file by file with one token, which Carbon
/// Forge holds to so many calls a minute, so a tree of any size meets the
/// limit. The copy waits as long as it is asked to and goes on.
#[tokio::test]
async fn a_tree_copy_waits_out_carbon_forges_call_limit() {
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = reads.clone();
    let started = start_answering(README_BEFORE, move |answers| {
        answers.insert(
            "blobs.get".to_string(),
            Answer::by(
                move |_| match counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => Answer::RateLimited(1),
                    _ => Answer::Result(blob_part(README_BEFORE)),
                },
            ),
        );
    })
    .await;

    started
        .answer
        .as_ref()
        .unwrap_or_else(|e| panic!("the start did not wait out the limit: {e:#}"));
    assert!(
        reads.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "the limited read was made again"
    );
    assert_eq!(started.temporal.len(), 1, "the run started once");
}

/// Whether `started` failed because its tree's host did not answer.
fn host_did_not_answer(started: &Started) -> bool {
    let Err(e) = &started.answer else {
        panic!("a start whose tree was not copied started");
    };
    assert!(started.temporal.is_empty(), "a failed start ran");
    e.downcast_ref::<aegis_orchestrator_core::domain::run_tree::TreeHostUnavailable>()
        .is_some()
}

/// AEGIS ADR-173, Update `retryable-2026-12-23`, X2: a start whose tree was
/// not copied because Carbon Forge did not answer, answered 5xx or limited
/// its calls past every wait is told from one Carbon Forge refused.
#[tokio::test]
async fn a_tree_whose_host_does_not_answer_is_told_from_a_refused_one() {
    for tool in ["trees.materialize", "blobs.get"] {
        for (answer, passes) in [
            (Answer::RateLimited(600), true),
            (Answer::Unavailable("SERVICE_UNAVAILABLE"), true),
            (Answer::Unavailable("UPSTREAM_UNAVAILABLE"), true),
            (Answer::RemoteError("no such tree".to_string()), false),
        ] {
            let started = start_answering(README_BEFORE, |answers| {
                answers.insert(tool.to_string(), answer);
            })
            .await;
            assert_eq!(
                host_did_not_answer(&started),
                passes,
                "{tool}: {:?}",
                started.answer
            );
        }
    }
}

/// The same of the token a workload's run is granted at Carbon Forge.
#[tokio::test]
async fn a_grant_carbon_forge_cannot_answer_now_is_told_from_a_refused_one() {
    for (status, passes) in [(503, true), (429, true), (400, false)] {
        let forge = TokenEndpoint::answering(
            status,
            json!({ "error": "refused", "error_description": "Not now." }),
        )
        .await;
        let started = start_workload_run(&forge, dispatched_lane_run()).await;
        assert_eq!(
            host_did_not_answer(&started),
            passes,
            "{status}: {:?}",
            started.answer
        );
    }
}

#[tokio::test]
async fn a_blob_that_does_not_hash_to_its_entry_refuses_the_start() {
    let started = start("not the README\n").await;
    let Err(refusal) = &started.answer else {
        panic!(
            "AEGIS ADR-147 C4: a blob that does not hash to its entry was materialized; Temporal was handed {:?}",
            started.temporal
        );
    };
    let text = refusal.to_string();
    assert!(
        text.contains("README.md") && text.contains(&sha256_hex(README_BEFORE.as_bytes())),
        "AEGIS ADR-147 C4: the refusal does not name the entry and its SHA-256: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

// ===========================================================================
// AEGIS ADR-147 Update `execution-token-2026-10-17`: the run's own token
// ===========================================================================

/// The run a start answered.
fn run_of(started: &Started) -> uuid::Uuid {
    let id = started
        .answer
        .as_ref()
        .unwrap_or_else(|e| panic!("the run did not start: {e:#}"));
    uuid::Uuid::parse_str(id).unwrap()
}

/// The run's terminal event, as the worker sends it.
async fn complete(started: &Started, run: uuid::Uuid) {
    let listener = aegis_orchestrator_core::infrastructure::TemporalEventListener::new(
        started.event_bus.clone(),
        started.executions.clone(),
    );
    listener.set_execution_tokens(started.service.clone());
    listener
        .handle_event(
            aegis_orchestrator_core::infrastructure::TemporalEventPayload {
                event_type: "WorkflowExecutionCompleted".to_string(),
                execution_id: run.to_string(),
                temporal_sequence_number: 100,
                final_blackboard: Some(json!({ "result": "done" })),
                timestamp: "2026-10-17T12:00:00Z".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn execution_token_is_minted_with_the_binding_before_the_tree_and_carries_its_calls() {
    let started = start(README_BEFORE).await;
    let run = run_of(&started);
    let calls = started.calls.lock().unwrap().clone();
    let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
    assert_eq!(
        tools,
        vec![
            "cortex.ground",
            "tokens.mint_execution",
            "trees.materialize",
            "blobs.get"
        ],
        "X2: the run's token was not minted once, after its workspace was grounded and before its tree"
    );
    let credential = |i: usize| calls[i].credential.as_ref().map(|c| c.value.clone());
    assert_eq!(
        credential(0).as_deref(),
        Some(TOKEN),
        "X2: the grounding is the binding's"
    );
    assert_eq!(
        credential(1).as_deref(),
        Some(TOKEN),
        "X2: the mint is the binding's"
    );
    for call in &calls[2..] {
        assert_eq!(
            call.credential.as_ref().map(|c| c.value.as_str()),
            Some(CHILD_TOKEN),
            "X3: {} carried the binding, not the run's execution token",
            call.tool
        );
    }
    let mint: Value = serde_json::from_str(&calls[1].arguments_json).unwrap();
    assert_eq!(
        mint,
        json!({
            "execution_id": run,
            "instance_id": INSTANCE_ID,
            "workspace_id": WORKSPACE,
            "tree_path": TREE_PATH,
            "lane_label": lane_of(run),
            "tools": ["blobs.get", "cortex.ground", "trees.materialize"],
            "lifetime_seconds": 86400
        }),
        "X2: the mint does not name the run, its tree, its lane, its declared tools and a day"
    );
    assert!(
        started.binding.holds_child(run),
        "X3: the child's secret was not kept"
    );
}

/// Carbon Forge ADR-0222: `tokens.mint_execution` declares no `workflow`
/// argument and refuses one it does not declare. A run's workflow reaches
/// Carbon Forge only in what AEGIS signs for the mint, never as a name the
/// caller asserts. So a run of the workflow `ci` mints its token with its
/// run, tree and lane and no `workflow`, every other argument as the X2 test
/// has them.
#[tokio::test]
async fn execution_token_mint_sends_no_workflow_argument() {
    let started = start_workflow_answering(workflow_named("ci"), README_BEFORE, |_| {}).await;
    let run = run_of(&started);
    let calls = calls_of(&started.calls);
    let mints: Vec<&Value> = calls
        .iter()
        .filter(|(tool, _)| tool == "tokens.mint_execution")
        .map(|(_, arguments)| arguments)
        .collect();
    assert_eq!(mints.len(), 1, "X2: the run's token was not minted once");
    assert_eq!(
        mints[0].get("workflow"),
        None,
        "ADR-0222: the mint sent the undeclared argument `workflow`, which Carbon Forge refuses"
    );
    assert_eq!(
        mints[0],
        &json!({
            "execution_id": run,
            "instance_id": INSTANCE_ID,
            "workspace_id": WORKSPACE,
            "tree_path": TREE_PATH,
            "lane_label": lane_of(run),
            "tools": ["blobs.get", "cortex.ground", "trees.materialize"],
            "lifetime_seconds": 86400
        }),
        "X2: the mint's arguments are not the run, its tree, its lane, its tools and its lifetime"
    );
}

#[tokio::test]
async fn execution_token_refused_mint_leaves_no_run_active_and_starts_nothing() {
    const REFUSAL: &str =
        "This token may not mint execution tokens: its owner has not allowed it in the token form.";
    let started = start_answering(README_BEFORE, |answers| {
        answers.insert(
            "tokens.mint_execution".to_string(),
            Answer::RemoteError(REFUSAL.to_string()),
        );
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("X2: a refused mint started the run");
    };
    assert!(
        refusal.to_string().contains(REFUSAL),
        "X2: the run was not refused with Carbon Forge's sentence: {refusal:#}"
    );
    assert!(
        started
            .executions
            .find_active_for_tenant(&started.tenant)
            .await
            .unwrap()
            .is_empty(),
        "X2: a run whose mint was refused is still active"
    );
    assert!(
        started.temporal.is_empty(),
        "X2: a refused run reached Temporal"
    );
    let tools: Vec<String> = calls_of(&started.calls)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(
        tools,
        vec!["cortex.ground", "tokens.mint_execution"],
        "X2: a run whose mint was refused reached its tree on the binding"
    );
}

#[tokio::test]
async fn execution_token_terminal_event_revokes_the_child_and_deletes_its_secret() {
    let started = start(README_BEFORE).await;
    let run = run_of(&started);
    assert!(started.binding.holds_child(run));
    complete(&started, run).await;
    let calls = started.calls.lock().unwrap().clone();
    let revokes: Vec<_> = calls
        .iter()
        .filter(|c| c.tool == "tokens.revoke_execution")
        .collect();
    assert_eq!(
        revokes.len(),
        1,
        "X4: the terminal event did not revoke the child once"
    );
    let args: Value = serde_json::from_str(&revokes[0].arguments_json).unwrap();
    assert_eq!(
        args,
        json!({ "token_id": CHILD_TOKEN_ID }),
        "X4: the revoke names another token"
    );
    assert_eq!(
        revokes[0].credential.as_ref().map(|c| c.value.as_str()),
        Some(TOKEN),
        "X4: the revoke is the binding's, the child's parent"
    );
    assert!(
        !started.binding.holds_child(run),
        "X4: the child's secret was not deleted on the terminal event"
    );
    // A second terminal event finds nothing to release.
    complete(&started, run).await;
    assert_eq!(
        calls_of(&started.calls)
            .iter()
            .filter(|(t, _)| t == "tokens.revoke_execution")
            .count(),
        1
    );
}

#[tokio::test]
async fn execution_token_secret_is_in_no_serialized_execution_record_or_event() {
    let mut started = start(README_BEFORE).await;
    let run = run_of(&started);
    let record = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run was persisted");
    let serialized = serde_json::to_string(&record).unwrap();
    assert!(
        !serialized.contains(CHILD_TOKEN) && !format!("{record:?}").contains(CHILD_TOKEN),
        "X3: the execution record carries the child's secret"
    );
    complete(&started, run).await;
    let record = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .unwrap();
    assert!(!serde_json::to_string(&record)
        .unwrap()
        .contains(CHILD_TOKEN));
    let mut seen = 0;
    while let Ok(event) = started.events.try_recv() {
        seen += 1;
        assert!(
            !format!("{event:?}").contains(CHILD_TOKEN),
            "X3: an event carries the child's secret: {event:?}"
        );
    }
    assert!(seen > 0, "the run published no event");
    for (tool, args) in calls_of(&started.calls) {
        assert!(
            !args.to_string().contains(CHILD_TOKEN),
            "X3: {tool}'s arguments carry the child's secret"
        );
    }
}

// ===========================================================================
// AEGIS ADR-149 C2: a run started on a lane of the person's own
// ===========================================================================

/// Start carbon-forge on `TREE_PATH` composed with the person's lane `LANE`,
/// Carbon Forge's answers changed by `answers`.
async fn start_on_lane(answers: impl FnOnce(&mut HashMap<String, Answer>)) -> Started {
    start_naming(
        workflow(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "lane": LANE }),
        README_BEFORE,
        answers,
    )
    .await
}

#[tokio::test]
async fn a_start_naming_a_lane_materializes_the_lane_and_records_its_composition() {
    let started = start_on_lane(|_| {}).await;
    let run = run_of(&started);
    let calls = started.calls.lock().unwrap().clone();
    let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
    let args = |i: usize| -> Value { serde_json::from_str(&calls[i].arguments_json).unwrap() };
    let at = |tool: &str| tools.iter().position(|t| *t == tool);
    let last = |tool: &str| tools.iter().rposition(|t| *t == tool);

    assert!(
        at("lanes.export").is_none(),
        "ITEM-2487: the start had the lane's whole diff built for its composition: {tools:?}"
    );
    let (Some(open), Some(mint), Some(materialize), Some(reread)) = (
        at("lanes.get"),
        at("tokens.mint_execution"),
        at("trees.materialize"),
        last("lanes.get"),
    ) else {
        panic!("AEGIS ADR-149 C2: the lane was not checked, minted for, materialized and checked again: {tools:?}");
    };
    assert!(
        open < mint && mint < materialize && materialize < reread,
        "AEGIS ADR-149 C2: the lane's composition was not read before the mint and again after the tree: {tools:?}"
    );
    for i in [open, reread] {
        assert_eq!(args(i)["label"].as_str(), Some(LANE));
        assert_eq!(args(i)["workspace"].as_str(), Some(WORKSPACE));
        assert_eq!(
            calls[i].credential.as_ref().map(|c| c.value.as_str()),
            Some(TOKEN),
            "the lane's checks are the binding's: {}",
            calls[i].tool
        );
    }
    assert_eq!(
        args(mint)["lane_label"].as_str(),
        Some(LANE),
        "X2: the run's token was not minted for the lane it started on"
    );
    let materialized = args(materialize);
    assert_eq!(materialized["lane"].as_str(), Some(LANE));
    assert_eq!(materialized["path_or_id"].as_str(), Some(TREE_PATH));
    assert_eq!(
        materialized.get("revision_id"),
        None,
        "a lane is composed on the trunk now; Carbon Forge takes no revision with it"
    );
    assert_eq!(
        calls[materialize]
            .credential
            .as_ref()
            .map(|c| c.value.as_str()),
        Some(CHILD_TOKEN),
        "X3: the tree was not read with the run's execution token"
    );

    let persisted = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run was persisted");
    let tree = &persisted.input["trees"][0];
    assert_eq!(tree["lane"].as_str(), Some(LANE));
    assert_eq!(
        tree["composition_hash"].as_str(),
        Some(LANE_COMPOSITION),
        "AEGIS ADR-149 C2: the run's record does not quote the composition it materialized"
    );
    assert!(
        tree["volume_id"].is_string(),
        "the run's tree names no volume: {tree}"
    );
}

/// The one `tokens.mint_execution` Carbon Forge received: its arguments.
fn the_mint(started: &Started) -> Value {
    let mints: Vec<Value> = calls_of(&started.calls)
        .into_iter()
        .filter(|(tool, _)| tool == "tokens.mint_execution")
        .map(|(_, arguments)| arguments)
        .collect();
    assert_eq!(mints.len(), 1, "X2: the run's token was not minted once");
    mints.into_iter().next().unwrap()
}

/// Carbon Forge ADR-0222 D3, D5: a run pinned to a lane's composition is
/// minted for with a SEAL mint attestation. This node signs it with its
/// SEAL key under its `kid`, as `typ` `seal-mint+jwt`, from its SEAL issuer
/// to the origin the tree server's own grounding names. Its claims name the
/// run's tenant, the run, its workflow by name and version, and the tree
/// path, lane and composition the mint names, and it lives at most 900 s.
#[tokio::test]
async fn a_start_on_a_lane_mints_with_a_seal_mint_attestation_of_its_run_workflow_and_composition()
{
    let mut workflow = workflow();
    workflow.metadata.version = Some("1.2.0".to_string());
    let started = start_naming(
        workflow.clone(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "lane": LANE }),
        README_BEFORE,
        |_| {},
    )
    .await;
    let run = run_of(&started);
    let mint = the_mint(&started);
    let Some(jws) = mint["attestation"].as_str() else {
        panic!("ADR-0222 D5: the run on a lane was minted for with no attestation: {mint}");
    };

    let header = jsonwebtoken::decode_header(jws).expect("the attestation is a compact JWS");
    assert_eq!(
        header.typ.as_deref(),
        Some("seal-mint+jwt"),
        "ADR-0222 D3: the attestation's typ"
    );
    let issuer =
        aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer::new(
            SEAL_PRIVATE_PEM,
            SEAL_ISSUER,
            &Default::default(),
        )
        .unwrap();
    assert_eq!(
        header.kid.as_deref(),
        Some(issuer.kid()),
        "the attestation names no kid of the SEAL key"
    );
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_issuer(&[SEAL_ISSUER]);
    validation.set_audience(&[FORGE_ORIGIN]);
    let claims: Value = jsonwebtoken::decode::<Value>(
        jws,
        &jsonwebtoken::DecodingKey::from_rsa_pem(SEAL_PUBLIC_PEM.as_bytes()).unwrap(),
        &validation,
    )
    .expect("the attestation does not verify with the SEAL key, from the SEAL issuer to the server's origin")
    .claims;
    assert_eq!(claims["tenant_id"].as_str(), Some(started.tenant.as_str()));
    assert_eq!(claims["exec_id"].as_str(), Some(run.to_string().as_str()));
    assert_eq!(
        claims["workflow_id"].as_str(),
        Some(workflow.metadata.name.as_str()),
        "a run that is not a pipeline's is not attested by its workflow's name, which every version shares: {claims}"
    );
    assert_eq!(claims["workflow_version"].as_str(), Some("1.2.0"));
    assert_eq!(claims["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(claims["lane"].as_str(), Some(LANE));
    assert_eq!(
        claims["composition_hash"].as_str(),
        Some(LANE_COMPOSITION),
        "ADR-0222 D3: the attestation does not name the composition the run was pinned to"
    );
    assert!(
        claims["jti"].as_str().is_some_and(|j| !j.is_empty()),
        "the attestation names no jti: {claims}"
    );
    let (iat, exp) = (
        claims["iat"].as_i64().unwrap(),
        claims["exp"].as_i64().unwrap(),
    );
    assert!(
        exp > iat && exp - iat <= 900,
        "the attestation lives {} s",
        exp - iat
    );
    assert_eq!(
        mint["lane_label"].as_str(),
        Some(LANE),
        "the attestation's lane is not the mint's"
    );
    assert_eq!(
        mint.get("workflow"),
        None,
        "ADR-0222: the mint names no workflow"
    );
}

/// A tree server whose grounding names no `origin` is one the attestation
/// cannot be addressed to: its run is minted for without one, as before
/// Carbon Forge answered it, and still starts.
#[tokio::test]
async fn a_server_whose_grounding_names_no_origin_is_minted_for_without_an_attestation() {
    let started = start_on_lane(|answers| {
        if let Some(Answer::Result(ground)) = answers.get_mut("cortex.ground") {
            ground.as_object_mut().unwrap().remove("origin");
        }
    })
    .await;
    run_of(&started);
    let mint = the_mint(&started);
    assert_eq!(
        mint.get("attestation"),
        None,
        "an attestation was signed with no audience the server named: {mint}"
    );
}

/// A run on a trunk revision works on a lane of its own that does not
/// exist when it is minted for, so there is no composition to attest: it is
/// minted for without an attestation, though the server names its origin.
#[tokio::test]
async fn a_start_on_a_revision_is_minted_for_without_an_attestation() {
    let started = start(README_BEFORE).await;
    run_of(&started);
    let mint = the_mint(&started);
    assert_eq!(
        mint.get("attestation"),
        None,
        "a run with no pinned composition was attested: {mint}"
    );
}

// ===========================================================================
// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31`: a run without a tree
// ===========================================================================

/// The line of a manifest's spec that names `WORKSPACE`.
fn names_the_workspace() -> String {
    format!("carbon_forge: {{ workspace: {WORKSPACE} }}")
}

/// A workflow that has nothing to do with code: it looks something up at
/// another server, resolves its alert with a `tool_call`, and ends with a
/// heartbeat. `spec` is one more line of its spec. Its schema is closed to
/// all but `task`.
fn site_check(spec: &str) -> aegis_orchestrator_core::domain::workflow::Workflow {
    WorkflowParser::parse_yaml(&format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: site-check
  version: "1.0.0"
  input_schema:
    type: object
    additionalProperties: false
    properties:
      task: {{ type: string }}
spec:
  {spec}
  initial_state: LOOK
  states:
    LOOK:
      kind: Action
      action: tool_call
      args: {{ tool: github.get_me }}
      transitions:
        - condition: on_success
          target: RESOLVE
    RESOLVE:
      kind: Action
      action: tool_call
      args: {{ tool: {SERVER}.alerts.resolve }}
      transitions:
        - condition: on_success
          target: BEAT
    BEAT:
      kind: Action
      action: alert_heartbeat
      args: {{ source: site-checks }}
      transitions: []
"#
    ))
    .unwrap()
}

/// `workflow` started by its person with `input`, naming no tree.
async fn start_without_a_tree(
    workflow: aegis_orchestrator_core::domain::workflow::Workflow,
    input: Value,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
) -> Started {
    start_naming_with(workflow, Value::Null, input, README_BEFORE, answers).await
}

/// The sentence that refused `started`, which reached no engine and was given
/// no token.
fn refused_before_any_mint(started: &Started) -> String {
    let Err(refusal) = &started.answer else {
        panic!("the run was started");
    };
    assert!(
        started.temporal.is_empty(),
        "a refused run reached Temporal"
    );
    assert!(
        calls_of(&started.calls)
            .iter()
            .all(|(tool, _)| tool != "tokens.mint_execution"),
        "a token was minted for a run that was refused"
    );
    refusal.to_string()
}

/// W2 to W4: one token for exactly the workspace and the Carbon Forge tools
/// the manifest names, minted with the person's binding, attested with no
/// tree, lane, composition or candidate, and revoked at the run's end.
#[tokio::test]
async fn a_run_naming_a_workspace_and_no_tree_is_minted_for_it_and_its_manifests_tools() {
    let started = start_without_a_tree(
        site_check(&names_the_workspace()),
        json!({ "task": "the task" }),
        |_| {},
    )
    .await;
    let run = run_of(&started);
    let calls = started.calls.lock().unwrap().clone();
    let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
    assert_eq!(tools, vec!["cortex.ground", "tokens.mint_execution"]);
    for call in &calls {
        let credential = call.credential.as_ref().map(|c| c.value.as_str());
        assert_eq!(credential, Some(TOKEN), "{}", call.tool);
    }

    let mut mint = the_mint(&started);
    let claims = attested(&mint);
    mint.as_object_mut().unwrap().remove("attestation");
    assert_eq!(
        mint,
        json!({
            "execution_id": run,
            "instance_id": INSTANCE_ID,
            "workspace_id": WORKSPACE,
            "tools": ["alerts.heartbeat", "alerts.resolve", "cortex.ground"],
            "lifetime_seconds": 86400
        }),
        "W2: the token is not for the workspace and the manifest's tools alone"
    );
    assert_eq!(claims["tenant_id"].as_str(), Some(started.tenant.as_str()));
    assert_eq!(claims["exec_id"].as_str(), Some(run.to_string().as_str()));
    assert_eq!(claims["workflow_id"].as_str(), Some("site-check"));
    assert_eq!(claims["workflow_version"].as_str(), Some("1.0.0"));
    for absent in [
        "tree",
        "lane",
        "composition_hash",
        "candidate",
        "pipeline_run",
    ] {
        assert_eq!(claims.get(absent), None, "W4: {absent}: {claims}");
    }

    assert!(
        !started.temporal[0].contains_key("carbon_forge"),
        "Temporal was handed the platform's `carbon_forge`"
    );
    assert!(
        started.binding.holds_child(run),
        "X3: the secret was not kept"
    );
    complete(&started, run).await;
    assert!(
        !started.binding.holds_child(run),
        "X4: the secret outlives the run"
    );
    assert!(
        calls_of(&started.calls)
            .iter()
            .any(|(tool, _)| tool == "tokens.revoke_execution"),
        "X4: the run's end did not revoke its token"
    );
}

/// W1, W6: a workspace named by the start alone is as good, and the run's
/// last step goes there with the run's own token. The workflow's closed
/// schema never sees the key.
#[tokio::test]
async fn a_start_may_name_the_workspace_and_the_heartbeat_goes_there() {
    let started = start_without_a_tree(
        site_check(""),
        json!({ "task": "the task", "carbon_forge": { "workspace": WORKSPACE } }),
        |answers| {
            answers.insert(
                "alerts.heartbeat".to_string(),
                Answer::Result(json!({ "ok": true })),
            );
        },
    )
    .await;
    let run = run_of(&started);
    assert_eq!(the_mint(&started)["workspace_id"].as_str(), Some(WORKSPACE));
    let answer = started
        .service
        .run_repository_action(
            &started.tenant,
            run,
            Some("BEAT"),
            "alert_heartbeat",
            Some(r#"{"source": "site-checks"}"#),
        )
        .await
        .expect("the heartbeat is answered");
    assert_eq!(answer.sentence, None, "{answer:?}");
    let calls = started.calls.lock().unwrap().clone();
    let beat = calls
        .iter()
        .find(|call| call.tool == "alerts.heartbeat")
        .expect("the heartbeat reached Carbon Forge");
    assert_eq!(
        beat.credential.as_ref().map(|c| c.value.as_str()),
        Some(CHILD_TOKEN)
    );
    let sent: Value = serde_json::from_str(&beat.arguments_json).unwrap();
    assert_eq!(
        sent,
        json!({ "workspace": WORKSPACE, "source": "site-checks" })
    );
}

/// W1: the manifest, the start and the tree name one workspace. A start that
/// names another is refused before anything is asked of Carbon Forge.
#[tokio::test]
async fn a_start_naming_another_workspace_than_its_manifest_or_its_tree_is_refused() {
    let another = json!({ "task": "t", "carbon_forge": { "workspace": "another" } });
    let of_manifest =
        start_without_a_tree(site_check(&names_the_workspace()), another.clone(), |_| {}).await;
    let of_tree = start_naming_with(
        workflow(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "revision": REVISION }),
        another,
        README_BEFORE,
        |_| {},
    )
    .await;
    for started in [of_manifest, of_tree] {
        let sentence = refused_before_any_mint(&started);
        assert!(
            sentence.contains(WORKSPACE) && sentence.contains("another"),
            "the refusal does not name both workspaces: {sentence}"
        );
        assert!(started.calls.lock().unwrap().is_empty());
    }
}

/// W1: a `carbon_forge` of any other shape refuses the start with the shape.
#[tokio::test]
async fn a_start_whose_carbon_forge_does_not_read_is_refused_with_the_shape() {
    for value in [
        json!(WORKSPACE),
        json!({ "workspace": " " }),
        json!({ "workspace": WORKSPACE, "tools": ["trees.put"] }),
    ] {
        let started = start_without_a_tree(
            site_check(""),
            json!({ "task": "t", "carbon_forge": value }),
            |_| {},
        )
        .await;
        let sentence = refused_before_any_mint(&started);
        assert!(sentence.contains("{workspace}"), "{value}: {sentence}");
    }
}

/// W2, W7: a person whom Carbon Forge gives no access to the workspace, or no
/// token, starts nothing there, and reads Carbon Forge's own sentence.
#[tokio::test]
async fn a_person_carbon_forge_refuses_in_the_workspace_starts_no_run() {
    const REFUSAL: &str = "No workspace of that name is in your reach.";
    for tool in ["cortex.ground", "tokens.mint_execution"] {
        let started = start_without_a_tree(
            site_check(&names_the_workspace()),
            json!({ "task": "t" }),
            |answers| {
                answers.insert(tool.to_string(), Answer::RemoteError(REFUSAL.to_string()));
            },
        )
        .await;
        let Err(refusal) = &started.answer else {
            panic!("{tool}: a refused run was started");
        };
        assert!(refusal.to_string().contains(REFUSAL), "{tool}: {refusal:#}");
        assert!(started.temporal.is_empty(), "{tool}");
        assert!(
            started
                .executions
                .find_active_for_tenant(&started.tenant)
                .await
                .unwrap()
                .is_empty(),
            "{tool}: a refused run is still active"
        );
    }
}

/// W2, W8: a run that names no workspace, or whose workflow names no Carbon
/// Forge tool, starts and is given no token.
#[tokio::test]
async fn a_run_with_no_workspace_or_no_carbon_forge_tool_is_given_no_token() {
    let no_tool = WorkflowParser::parse_yaml(&format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: note
spec:
  {}
  initial_state: NOTE
  states:
    NOTE:
      kind: ContainerRun
      name: note
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
"#,
        names_the_workspace()
    ))
    .unwrap();
    for workflow in [site_check(""), no_tool] {
        let started = start_without_a_tree(workflow, json!({ "task": "t" }), |_| {}).await;
        run_of(&started);
        assert!(
            started.calls.lock().unwrap().is_empty(),
            "a run given no token called Carbon Forge"
        );
    }
}

/// W7: a run a workload started has no person, so a workspace gives it no
/// token.
#[tokio::test]
async fn a_workload_started_run_is_given_no_token_for_a_workspace() {
    let started = start_naming_as(
        site_check(&names_the_workspace()),
        Value::Null,
        json!({ "task": "t" }),
        README_BEFORE,
        |_| {},
        Starter::Workload {
            origin: FORGE_ORIGIN.to_string(),
        },
    )
    .await;
    run_of(&started);
    assert!(started.calls.lock().unwrap().is_empty());
}

/// W5: a run on a trunk revision whose workflow names an alert tool is
/// attested by its tree and its own lane, which its mint names too, and by no
/// composition. One that names none is not
/// (`a_start_on_a_revision_is_minted_for_without_an_attestation`).
#[tokio::test]
async fn a_revision_run_that_alerts_is_attested_with_no_composition() {
    let started = start_workflow_answering(site_check(""), README_BEFORE, |_| {}).await;
    let run = run_of(&started);
    let mint = the_mint(&started);
    assert_eq!(mint["tree_path"].as_str(), Some(TREE_PATH));
    assert_eq!(mint["lane_label"], json!(lane_of(run)));
    let claims = attested(&mint);
    assert_eq!(claims["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(claims["lane"], json!(lane_of(run)));
    for absent in ["composition_hash", "candidate"] {
        assert_eq!(claims.get(absent), None, "{absent}: {claims}");
    }
}

#[tokio::test]
async fn a_lane_that_moved_while_the_start_materialized_it_refuses_the_start_and_revokes_its_token()
{
    let started = start_on_lane(|answers| {
        answers.insert(
            "lanes.get".to_string(),
            Answer::sequence([lane_open(), lane_open_at(LANE_COMPOSITION_MOVED)]),
        );
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a lane that moved under the start was materialized");
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE)
            && text.contains(LANE_COMPOSITION)
            && text.contains(LANE_COMPOSITION_MOVED),
        "AEGIS ADR-149 C2: the refusal does not name the lane and both compositions: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
    assert!(
        started
            .executions
            .find_active_for_tenant(&started.tenant)
            .await
            .unwrap()
            .is_empty(),
        "a refused start was persisted"
    );
    // The start's guard releases the token as the refused start unwinds.
    let mut tools: Vec<String> = Vec::new();
    for _ in 0..100 {
        tools = calls_of(&started.calls)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        if tools.iter().any(|t| t == "tokens.revoke_execution") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        tools.iter().any(|t| t == "tokens.revoke_execution"),
        "X4: the refused run's execution token was not revoked: {tools:?}"
    );
}

/// The lane listed in two pages, the first naming the pinned composition and
/// the second `second`.
fn in_two_pages(second: &'static str) -> Answer {
    Answer::by(move |args| {
        let mut page = materialized_for(args);
        if args["offset"].as_u64().unwrap_or(0) == 0 {
            page["next_offset"] = json!(1);
        } else {
            page["entries"][0]["path"] = json!("second.md");
            page["composition_hash"] = json!(second);
        }
        Answer::Result(page)
    })
}

/// AEGIS ADR-149 C2: `lanes.get` answers the pinned composition before and
/// after, and the page between them names another.
#[tokio::test]
async fn a_page_read_at_another_composition_refuses_the_start() {
    let started = start_on_lane(|answers| {
        let mut page = materialized();
        page["composition_hash"] = json!(LANE_COMPOSITION_MOVED);
        answers.insert("trees.materialize".to_string(), Answer::Result(page));
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a page of another composition was materialized");
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE)
            && text.contains(LANE_COMPOSITION)
            && text.contains(LANE_COMPOSITION_MOVED),
        "AEGIS ADR-149 C2: the refusal does not name the lane and both compositions: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

#[tokio::test]
async fn a_second_page_read_at_another_composition_refuses_the_start() {
    let same = start_on_lane(|answers| {
        answers.insert(
            "trees.materialize".to_string(),
            in_two_pages(LANE_COMPOSITION),
        );
    })
    .await;
    assert!(
        same.answer.is_ok(),
        "a lane whose two pages name the pinned composition did not start"
    );

    let started = start_on_lane(|answers| {
        answers.insert(
            "trees.materialize".to_string(),
            in_two_pages(LANE_COMPOSITION_MOVED),
        );
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a second page of another composition was materialized");
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE_COMPOSITION_MOVED),
        "AEGIS ADR-149 C2: the refusal does not name the second page's composition: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

#[tokio::test]
async fn a_lanes_page_that_names_no_composition_refuses_the_start() {
    let started = start_on_lane(|answers| {
        answers.insert(
            "trees.materialize".to_string(),
            Answer::Result(materialized()),
        );
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a page naming no composition was materialized");
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE) && text.contains("composition_hash"),
        "AEGIS ADR-149 C2: the refusal does not name the lane and what its page lacks: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

/// ITEM-2487: a lane abandoned while its tree was copied still composes as
/// it did, so its composition alone does not tell that it closed.
#[tokio::test]
async fn a_lane_that_closed_while_the_start_materialized_it_refuses_the_start() {
    let started = start_on_lane(|answers| {
        let mut abandoned = lane_open();
        abandoned["status"] = json!("abandoned");
        abandoned["landable"] = json!(false);
        answers.insert(
            "lanes.get".to_string(),
            Answer::sequence([lane_open(), abandoned]),
        );
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a run started on a lane that closed under it");
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE) && text.contains("abandoned"),
        "AEGIS ADR-149 C2: the refusal does not name the lane and its status: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

/// ITEM-2487: a lane is refused for a conflict anywhere on it, as its export
/// was, also when the run's own tree composes.
#[tokio::test]
async fn a_lane_with_a_conflict_outside_the_runs_tree_refuses_before_any_token_is_minted() {
    let started = start_on_lane(|answers| {
        let mut conflicted = lane_open();
        conflicted["landable"] = json!(false);
        conflicted["conflicts"] =
            json!([{ "entity_kind": "page", "path": "guides/deploy", "reason": "no_match" }]);
        answers.insert("lanes.get".to_string(), Answer::Result(conflicted));
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a run started on a lane in conflict with the trunk");
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE) && text.contains("guides/deploy"),
        "AEGIS ADR-149 C2: the refusal does not name the lane and its conflict: {text}"
    );
    let tools: Vec<String> = calls_of(&started.calls)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(
        tools,
        vec!["lanes.get"],
        "X2: a lane no run may start on was read further"
    );
}

/// ITEM-2487: an answer that does not list the lane's conflicts does not say
/// that it has none.
#[tokio::test]
async fn a_lane_whose_conflicts_are_not_listed_refuses_before_any_token_is_minted() {
    for conflicts in [None, Some(json!(null)), Some(json!(0)), Some(json!({}))] {
        let said = format!("{conflicts:?}");
        let started = start_on_lane(|answers| {
            let mut short = lane_open();
            match conflicts {
                Some(conflicts) => short["conflicts"] = conflicts,
                None => drop(short.as_object_mut().unwrap().remove("conflicts")),
            }
            answers.insert("lanes.get".to_string(), Answer::Result(short));
        })
        .await;
        let Err(refusal) = &started.answer else {
            panic!("AEGIS ADR-149 C2: a run started on a lane that listed no conflicts: {said}");
        };
        let text = refusal.to_string();
        assert!(
            text.contains(LANE) && text.contains("conflicts"),
            "AEGIS ADR-149 C2: the refusal does not name the lane and what is missing: {text}"
        );
        let tools: Vec<String> = calls_of(&started.calls)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert_eq!(tools, vec!["lanes.get"], "{said}");
    }
}

#[tokio::test]
async fn a_start_naming_a_lane_that_is_not_open_refuses_before_any_token_is_minted() {
    for status in ["landed", "merged", "abandoned"] {
        let started = start_on_lane(|answers| {
            let mut closed = lane_open();
            closed["status"] = json!(status);
            closed["landable"] = json!(false);
            answers.insert("lanes.get".to_string(), Answer::Result(closed));
        })
        .await;
        let Err(refusal) = &started.answer else {
            panic!("AEGIS ADR-149 C2: a run started on a lane that is {status}");
        };
        let text = refusal.to_string();
        assert!(
            text.contains(LANE) && text.contains(status),
            "AEGIS ADR-149 C2: the refusal does not name the lane and its status: {text}"
        );
        let tools: Vec<String> = calls_of(&started.calls)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert!(
            !tools.iter().any(|t| t == "tokens.mint_execution"),
            "X2: a token was minted for a lane that is {status}: {tools:?}"
        );
        assert!(
            started.temporal.is_empty(),
            "a refused start on a lane that is {status} reached Temporal"
        );
    }
}

#[tokio::test]
async fn a_lane_in_conflict_with_the_trunk_refuses_the_start() {
    let started = start_on_lane(|answers| {
        answers.insert(
            "trees.materialize".to_string(),
            Answer::Result(json!({
                "tree_id": "8a1f3b2c-0000-4000-8000-000000000001",
                "path": TREE_PATH,
                "current_revision_id": REVISION,
                "conflict": { "lane": LANE, "entries": ["README.md"] },
                "entries": [],
                "next_offset": null
            })),
        );
    })
    .await;
    let Err(refusal) = &started.answer else {
        panic!(
            "AEGIS ADR-149 C2: a lane in conflict with the trunk was materialized as an empty tree"
        );
    };
    let text = refusal.to_string();
    assert!(
        text.contains(LANE) && text.contains("conflict"),
        "AEGIS ADR-149 C2: the refusal does not name the lane's conflict: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

#[tokio::test]
async fn a_start_naming_both_a_revision_and_a_lane_is_refused() {
    let started = start_naming(
        workflow(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "revision": REVISION, "lane": LANE }),
        README_BEFORE,
        |_| {},
    )
    .await;
    let Err(refusal) = &started.answer else {
        panic!("AEGIS ADR-149 C2: a start naming both a revision and a lane was taken");
    };
    let text = refusal.to_string();
    assert!(
        text.contains("revision") && text.contains("lane"),
        "the refusal does not say a tree is named by a revision or a lane: {text}"
    );
    assert!(
        calls_of(&started.calls).is_empty(),
        "a malformed start reached Carbon Forge"
    );
}

// ===========================================================================
// AEGIS ADR-167 D12: carbon-tree-check's verdict, a `tool_call` on
// `lanes.approve` with the run's execution token
// ===========================================================================

/// The candidate a `cut.prepared` pipeline run checks: Carbon Forge's
/// `carbon_pipeline.snapshot_id` (Carbon Forge ADR-0216 D2).
const CANDIDATE: &str = "6c1d2e3f-0000-4000-8000-0000000000c1";

/// A gate's workflow, as a pipeline names it: its schema admits the
/// `carbon_pipeline` Carbon Forge dispatches it with.
fn cut_check() -> aegis_orchestrator_core::domain::workflow::Workflow {
    WorkflowParser::parse_yaml(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: carbon-ci
  version: "1.0.0"
  input_schema:
    type: object
    properties:
      carbon_pipeline: { type: object }
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "alpine:3.20"
      command: ["cat", "/workspace/tree/README.md"]
      volumes:
        - name: tree
          mount_path: /workspace/tree
          read_only: true
      transitions: []
"#,
    )
    .unwrap()
}

/// `carbon_pipeline` as Carbon Forge dispatches a cut run of `event` on
/// `TREE_PATH` at `REVISION`, for the candidate `CANDIDATE`.
fn cut_run_input(event: &str) -> Value {
    json!({
        "carbon_pipeline": {
            "run_id": "0d0d0d0d-0000-4000-8000-0000000000d1",
            "pipeline": "checks",
            "event": event,
            "tree": TREE_PATH,
            "lane": null,
            "revision_id": REVISION,
            "composition_hash": null,
            "seal_hash": "f".repeat(64),
            "cut": "v1.4.0",
            "snapshot_id": CANDIDATE,
        }
    })
}

/// [`cut_check`] started as Carbon Forge starts a cut run of `event`, its
/// tree at `REVISION`; Carbon Forge answers that the candidate holds
/// `held` of the tree.
async fn start_cut_run(event: &str, held: i64) -> Started {
    start_naming_with(
        cut_check(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "revision": REVISION }),
        cut_run_input(event),
        README_BEFORE,
        |answers| {
            answers.insert(
                "trees.get".to_string(),
                Answer::Result(json!({
                    "path": TREE_PATH,
                    "revision_id": held,
                    "entries": [],
                })),
            );
        },
    )
    .await
}

/// The claims of the mint's attestation, verified with the SEAL key from the
/// SEAL issuer to the tree server's origin.
fn attested(mint: &Value) -> Value {
    let Some(jws) = mint["attestation"].as_str() else {
        panic!("the mint carries no attestation: {mint}");
    };
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_issuer(&[SEAL_ISSUER]);
    validation.set_audience(&[FORGE_ORIGIN]);
    jsonwebtoken::decode::<Value>(
        jws,
        &jsonwebtoken::DecodingKey::from_rsa_pem(SEAL_PUBLIC_PEM.as_bytes()).unwrap(),
        &validation,
    )
    .expect("the attestation does not verify with the SEAL key")
    .claims
}

/// ADR-167 D12, amended for Carbon Forge ADR-0216 D2: a `cut.prepared` run
/// checks its candidate, so it is minted for the candidate, not a tree path
/// and lane, and its SEAL mint attestation names that candidate with no
/// lane or composition. Carbon Forge mints that child to approve only the
/// candidate, and only when the attestation names it.
#[tokio::test]
async fn a_cut_prepared_run_is_minted_for_its_candidate_with_an_attestation_naming_it() {
    let started = start_cut_run("cut.prepared", REVISION).await;
    let run = run_of(&started);
    let mint = the_mint(&started);
    assert_eq!(
        mint["candidate"].as_str(),
        Some(CANDIDATE),
        "the cut.prepared run was not minted for its candidate: {mint}"
    );
    assert_eq!(
        (mint.get("tree_path"), mint.get("lane_label")),
        (None, None),
        "a candidate's mint names a tree path or lane: {mint}"
    );
    let claims = attested(&mint);
    assert_eq!(
        claims["candidate"].as_str(),
        Some(CANDIDATE),
        "the attestation does not name the candidate: {claims}"
    );
    assert_eq!(claims["exec_id"].as_str(), Some(run.to_string().as_str()));
    assert_eq!(
        claims["workflow_id"].as_str(),
        Some("carbon-ci"),
        "a pipeline's run is not attested with the workflow Carbon Forge dispatched it to: {claims}"
    );
    assert_eq!(claims["workflow_version"].as_str(), Some("1.0.0"));
    assert_eq!(claims["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(
        (claims.get("lane"), claims.get("composition_hash")),
        (None, None),
        "a candidate's attestation names a lane or composition: {claims}"
    );
}

/// Only a `cut.prepared` run checks a candidate: a run of any other event
/// is minted for its tree and lane, and nothing it is minted with names a
/// candidate, though its `carbon_pipeline` names the cut's snapshot.
#[tokio::test]
async fn a_run_of_any_other_event_is_minted_for_no_candidate() {
    let started = start_cut_run("cut.taken", REVISION).await;
    run_of(&started);
    let mint = the_mint(&started);
    assert_eq!(
        mint.get("candidate"),
        None,
        "a cut.taken run was minted for a candidate: {mint}"
    );
    assert_eq!(mint["tree_path"].as_str(), Some(TREE_PATH));
    if mint.get("attestation").is_some() {
        assert_eq!(attested(&mint).get("candidate"), None);
    }
}

/// The attestation says what ran: a `cut.prepared` run whose tree is not
/// the revision its candidate holds would approve a candidate it never
/// checked, so it is refused, naming both revisions, before any token is
/// minted.
#[tokio::test]
async fn a_cut_prepared_run_on_a_revision_its_candidate_does_not_hold_is_refused_before_any_mint() {
    let started = start_cut_run("cut.prepared", REVISION + 1).await;
    let Err(refusal) = &started.answer else {
        panic!("a cut.prepared run on another revision than its candidate's started");
    };
    let sentence = refusal.to_string();
    assert!(
        sentence.contains(CANDIDATE)
            && sentence.contains(&(REVISION + 1).to_string())
            && sentence.contains(&REVISION.to_string()),
        "the refusal does not name the candidate and both revisions: {sentence}"
    );
    assert!(
        calls_of(&started.calls)
            .iter()
            .all(|(tool, _)| tool != "tokens.mint_execution"),
        "a token was minted for a run that was refused"
    );
}

/// [`cut_check`] as Carbon Forge dispatches an inline spec: the ephemeral
/// version named `<tree path>/<pipeline>` at the file's blob sha256 (AEGIS
/// ADR-173 D1, U1).
fn pipeline_workflow(
    pipeline: &str,
    sha256: &str,
) -> aegis_orchestrator_core::domain::workflow::Workflow {
    let mut workflow = cut_check();
    workflow.metadata.name = format!("{TREE_PATH}/{pipeline}");
    workflow.metadata.version = Some(sha256.to_string());
    workflow
}

/// `workflow` started as Carbon Forge starts a `lane.updated` run of
/// `pipeline` on the lane `LANE` at its composition.
async fn start_lane_pipeline(
    workflow: aegis_orchestrator_core::domain::workflow::Workflow,
    pipeline: &str,
) -> Started {
    start_naming_with(
        workflow,
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "lane": LANE }),
        json!({
            "carbon_pipeline": {
                "run_id": "0d0d0d0d-0000-4000-8000-0000000000d2",
                "pipeline": pipeline,
                "event": "lane.updated",
                "tree": TREE_PATH,
                "lane": LANE,
                "revision_id": null,
                "composition_hash": LANE_COMPOSITION,
                "seal_hash": "f".repeat(64),
            }
        }),
        README_BEFORE,
        |_| {},
    )
    .await
}

/// ADR-167 D12, Update of 2026-12-21 (a Carbon pipeline run's workflow):
/// a run Carbon Forge dispatched as a pipeline is attested with the
/// workflow name and version it was dispatched to, which Carbon Forge
/// records on the run and a gate names (Carbon SCM R12.5a), never the
/// per-version id.
#[tokio::test]
async fn a_carbon_pipeline_run_is_attested_with_the_workflow_name_and_version_it_was_dispatched_to()
{
    let sha256 = "a".repeat(64);
    let workflow = pipeline_workflow("ci", &sha256);
    let started = start_lane_pipeline(workflow.clone(), "ci").await;
    run_of(&started);
    let claims = attested(&the_mint(&started));
    let dispatched = format!("{TREE_PATH}/ci");
    assert_eq!(
        (
            claims["workflow_id"].as_str(),
            claims["workflow_version"].as_str()
        ),
        (Some(dispatched.as_str()), Some(sha256.as_str())),
        "the attestation does not name the workflow Carbon Forge dispatched the run to: {claims}"
    );
    assert_ne!(
        claims["workflow_id"].as_str(),
        Some(workflow.id.to_string().as_str()),
        "a pipeline's run is attested with its per-version id: {claims}"
    );
}

/// Each pipeline's run is attested with its own workflow: a run of another
/// pipeline of the same tree names that pipeline and its own version.
#[tokio::test]
async fn a_run_of_another_pipeline_is_attested_with_its_own_workflow_name() {
    let sha256 = "b".repeat(64);
    let started = start_lane_pipeline(pipeline_workflow("deploy", &sha256), "deploy").await;
    run_of(&started);
    let claims = attested(&the_mint(&started));
    let dispatched = format!("{TREE_PATH}/deploy");
    assert_eq!(
        (
            claims["workflow_id"].as_str(),
            claims["workflow_version"].as_str()
        ),
        (Some(dispatched.as_str()), Some(sha256.as_str())),
        "the run of another pipeline is not attested with its own workflow: {claims}"
    );
}

/// ADR-167 D12, Update of 2026-12-22 (CLAUSE-1199; aegis-architecture
/// ITEM-275): only a workload-started run's mint attestation, the assertion
/// of its grant at Carbon Forge's token endpoint, names `pipeline_run`. An
/// attestation sent to `tokens.mint_execution` with a person's binding names
/// none: not for a run Carbon Forge dispatched as a pipeline run, whose input
/// carries `carbon_pipeline.run_id`, and not for a plain run on a lane.
#[tokio::test]
async fn a_person_binding_mint_attestation_names_no_pipeline_run() {
    let pipeline = start_lane_pipeline(pipeline_workflow("ci", &"a".repeat(64)), "ci").await;
    run_of(&pipeline);
    let claims = attested(&the_mint(&pipeline));
    assert!(
        claims.get("pipeline_run").is_none(),
        "a pipeline run minted for with a person's binding is attested naming a pipeline_run: {claims}"
    );

    let plain = start_naming(
        workflow(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "lane": LANE }),
        README_BEFORE,
        |_| {},
    )
    .await;
    run_of(&plain);
    let claims = attested(&the_mint(&plain));
    assert!(
        claims.get("pipeline_run").is_none(),
        "a run on a lane minted for with a person's binding is attested naming a pipeline_run: {claims}"
    );
}

/// carbon-tree-check as registered, its `tool_call`s naming this node's tree
/// server `SERVER` as the template names `carbon-forge`.
fn carbon_tree_check() -> aegis_orchestrator_core::domain::workflow::Workflow {
    let yaml = include_str!("../../../cli/templates/workflows/carbon-tree-check.yaml").replace(
        "carbon-forge.lanes.approve",
        &format!("{SERVER}.lanes.approve"),
    );
    WorkflowParser::parse_yaml(&yaml).expect("carbon-tree-check parses")
}

/// `state`'s `args.args` of carbon-tree-check, rendered against
/// `blackboard` as the worker renders an Action's args (its `json` helper
/// is `JSON.stringify`).
fn rendered_call(state: &str, blackboard: &Value) -> Value {
    use aegis_orchestrator_core::domain::workflow::{StateKind, StateName};
    let workflow = carbon_tree_check();
    let name = StateName::new(state).expect("a state name");
    let StateKind::Action { args, .. } = &workflow.spec.states[&name].kind else {
        panic!("{state} is not an Action");
    };
    let mut handlebars = handlebars::Handlebars::new();
    handlebars::handlebars_helper!(json: |v: Json| serde_json::to_string(v).unwrap());
    handlebars.register_helper("json", Box::new(json));
    let rendered = handlebars
        .render_template(&args["args"], blackboard)
        .unwrap_or_else(|e| panic!("{state}'s args do not render: {e}"));
    let call: Value = serde_json::from_str(&rendered)
        .unwrap_or_else(|e| panic!("{state}'s args render to no JSON ({e}): {rendered}"));
    json!({ "tool": args["tool"], "args": call })
}

/// ADR-167 D12 with X1: carbon-tree-check started on a lane is minted for
/// with `lanes.approve` in its token's reach, because its manifest's
/// `tool_call` states name it on the tree server; its blackboard carries
/// the run's tree; and its verdict, the `tool_call` the worker sends,
/// reaches `lanes.approve` with the run's execution token, naming the lane
/// it checked at the composition its start pinned (D12.2).
#[tokio::test]
async fn carbon_tree_check_approves_its_lane_at_its_composition_with_the_runs_token() {
    let started = start_naming_with(
        carbon_tree_check(),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "lane": LANE }),
        json!({ "check_command": "true" }),
        README_BEFORE,
        |answers| {
            answers.insert(
                "lanes.approve".to_string(),
                Answer::Result(json!({ "approval_id": "a1", "conclusion": "success" })),
            );
        },
    )
    .await;
    let run = run_of(&started);

    let tools: Vec<String> = the_mint(&started)["tools"]
        .as_array()
        .expect("the mint names its tools")
        .iter()
        .filter_map(|t| t.as_str().map(str::to_string))
        .collect();
    assert!(
        tools.iter().any(|t| t == "lanes.approve"),
        "X1: carbon-tree-check's token cannot reach the lanes.approve its verdict calls: {tools:?}"
    );

    let blackboard = started.blackboards[0]
        .clone()
        .expect("the start handed Temporal a blackboard");
    assert_eq!(
        blackboard.get("tree"),
        Some(&json!({
            "workspace": WORKSPACE,
            "path": TREE_PATH,
            "lane": LANE,
            "composition_hash": LANE_COMPOSITION,
        })),
        "D12.2: the run's blackboard does not name the lane it checks at its pinned composition"
    );

    let call = rendered_call("APPROVE", &serde_json::to_value(&blackboard).unwrap());
    let answer = started
        .service
        .run_host_action(
            &started.tenant,
            run,
            Some("APPROVE"),
            "tool_call",
            &json!({
                "tool": call["tool"],
                "args": serde_json::to_string(&call["args"]).unwrap(),
            })
            .to_string(),
        )
        .await;
    assert!(
        answer.ok,
        "the verdict's tool_call was refused: {:?}",
        answer.sentence
    );
    let calls = started.calls.lock().unwrap().clone();
    let Some(approve) = calls.iter().find(|c| c.tool == "lanes.approve") else {
        let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
        panic!("the verdict did not reach lanes.approve: {tools:?}");
    };
    assert_eq!(
        approve.credential.as_ref().map(|c| c.value.as_str()),
        Some(CHILD_TOKEN),
        "X3: the verdict did not go with the run's execution token"
    );
    let args: Value = serde_json::from_str(&approve.arguments_json).unwrap();
    assert_eq!(args["lane"].as_str(), Some(LANE));
    assert_eq!(args["composition_hash"].as_str(), Some(LANE_COMPOSITION));
    assert_eq!(args["workspace"].as_str(), Some(WORKSPACE));
    assert_eq!(args["conclusion"].as_str(), Some("success"));

    // A failed check's verdict carries its note, rendered to one JSON
    // string whatever the output holds.
    let mut failed = serde_json::to_value(&blackboard).unwrap();
    failed["CHECK"] = json!({ "output": { "stderr": "the check exited 1\n\"quoted\" \\ path\n" } });
    let failure = rendered_call("REPORT_FAILURE", &failed);
    assert_eq!(failure["args"]["conclusion"].as_str(), Some("failure"));
    assert_eq!(
        failure["args"]["note"].as_str(),
        Some("the check exited 1\n\"quoted\" \\ path\n")
    );
    assert_eq!(failure["args"]["lane"].as_str(), Some(LANE));
}

// ===========================================================================
// ITEM-1112: a submodule link's files, at the commit the tree pins
// ===========================================================================

/// AEGIS ADR-147 C4 materializes the named revision into the run's volume
/// `tree`. A submodule link (Carbon SCM R3.12) pins another tree at a cut;
/// the run's checkout holds that cut's files under the link's path, as
/// `carbon materialize --recurse` does and as a git checkout with its
/// submodules does: `trees.materialize` with `recurse` answers them, marked
/// `within` the link (R3.32), and each blob is read in the workspace the
/// link's reference names (R1.1) and verified against its SHA-256 (R3.31).
#[tokio::test]
async fn a_runs_tree_holds_each_submodules_files_at_the_commit_its_tree_pins() {
    let started = start_answering(README_BEFORE, |answers| {
        answers.insert("trees.materialize".to_string(), materialize_with_link());
        answers.insert(
            "blobs.get".to_string(),
            Answer::by(|args| {
                let sha = args["sha256"].as_str().unwrap_or_default();
                let workspace = args["workspace"].as_str().unwrap_or_default();
                if sha == sha256_hex(README_BEFORE.as_bytes()) && workspace == WORKSPACE {
                    Answer::Result(blob_part(README_BEFORE))
                } else if sha == sha256_hex(PROTO_BYTES.as_bytes()) && workspace == LINK_WORKSPACE {
                    Answer::Result(blob_part(PROTO_BYTES))
                } else {
                    Answer::RemoteError(format!("Workspace {workspace} holds no blob {sha}."))
                }
            }),
        );
    })
    .await;
    let id = started
        .answer
        .as_ref()
        .unwrap_or_else(|e| panic!("ITEM-1112: the run did not start: {e:#}"));

    let calls = calls_of(&started.calls);
    assert!(
        calls
            .iter()
            .any(|(t, a)| t == "trees.materialize" && a["recurse"].as_bool() == Some(true)),
        "Carbon SCM R3.32: the run's tree was read without its submodules' entries: {calls:?}"
    );
    let read_in = calls
        .iter()
        .find(|(t, a)| {
            t == "blobs.get"
                && a["sha256"].as_str() == Some(sha256_hex(PROTO_BYTES.as_bytes()).as_str())
        })
        .map(|(_, a)| a["workspace"].clone());
    assert_eq!(
        read_in,
        Some(json!(LINK_WORKSPACE)),
        "Carbon SCM R1.1: the submodule's blob was not read in the workspace its reference names"
    );

    let run = ExecutionId(uuid::Uuid::parse_str(id).unwrap());
    let persisted = started
        .executions
        .find_by_id_for_tenant(&started.tenant, run)
        .await
        .unwrap()
        .expect("the run was persisted");
    let tree = &persisted.input["trees"][0];
    let volume = tree["volume_id"]
        .as_str()
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
        .map(VolumeId)
        .unwrap_or_else(|| panic!("AEGIS ADR-147 C4: the run's tree names no volume: {tree}"));
    let volume = started
        .volumes
        .find_by_id(volume)
        .await
        .unwrap()
        .expect("the run's tree volume exists");
    let aegis_orchestrator_core::domain::volume::VolumeBackend::HostPath { path } = &volume.backend
    else {
        panic!("the run's tree volume is not on this node's disk: {volume:?}");
    };
    let root = started
        ._dirs
        .path()
        .join("fsal")
        .join(path.strip_prefix("/").unwrap_or(path));
    assert_eq!(
        std::fs::read_to_string(root.join("README.md"))
            .ok()
            .as_deref(),
        Some(README_BEFORE),
        "AEGIS ADR-147 C4: the tree's own file is not in its volume"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(PROTO_FILE))
            .ok()
            .as_deref(),
        Some(PROTO_BYTES),
        "ITEM-1112: the run's tree does not hold the submodule's file at {PROTO_FILE}"
    );
    assert!(
        tree["blobs"]
            .as_array()
            .is_some_and(|blobs| blobs.contains(&json!({
                "path": PROTO_FILE,
                "sha256": sha256_hex(PROTO_BYTES.as_bytes()),
                "mode": "100644"
            }))),
        "AEGIS ADR-147 C4: the run's record does not quote the submodule's blob: {}",
        tree["blobs"]
    );
}

/// `trees.materialize` and `blobs.get` of a tree holding `entries`, each
/// `(path, mode, bytes)`; a link's bytes are its target (ITEM-1418).
fn tree_of(entries: &[(&str, &str, &str)]) -> (Answer, Answer) {
    let listed: Vec<Value> = entries
        .iter()
        .map(|(path, mode, bytes)| {
            json!({
                "path": path,
                "mode": mode,
                "size": bytes.len(),
                "sha256": sha256_hex(bytes.as_bytes()),
                "url": null
            })
        })
        .collect();
    let mut answer = materialized();
    answer["entries"] = json!(listed);
    let blobs: HashMap<String, String> = entries
        .iter()
        .map(|(_, _, bytes)| (sha256_hex(bytes.as_bytes()), bytes.to_string()))
        .collect();
    (
        Answer::Result(answer),
        Answer::by(move |args| {
            let sha = args["sha256"].as_str().unwrap_or_default();
            match blobs.get(sha) {
                Some(bytes) => Answer::Result(blob_part(bytes)),
                None => Answer::RemoteError(format!("No blob {sha}.")),
            }
        }),
    )
}

/// The run's persisted tree, and its volume's root on this node's disk.
async fn tree_volume(started: &Started) -> (Value, std::path::PathBuf) {
    let run = ExecutionId(run_of(started));
    let persisted = started
        .executions
        .find_by_id_for_tenant(&started.tenant, run)
        .await
        .unwrap()
        .expect("the run was persisted");
    let tree = persisted.input["trees"][0].clone();
    let volume = tree["volume_id"]
        .as_str()
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
        .map(VolumeId)
        .expect("the run's tree names its volume");
    let volume = started
        .volumes
        .find_by_id(volume)
        .await
        .unwrap()
        .expect("the run's tree volume exists");
    let aegis_orchestrator_core::domain::volume::VolumeBackend::HostPath { path } = &volume.backend
    else {
        panic!("the run's tree volume is not on this node's disk: {volume:?}");
    };
    let root = started
        ._dirs
        .path()
        .join("fsal")
        .join(path.strip_prefix("/").unwrap_or(path));
    (tree, root)
}

/// ITEM-1418: a run's tree holds each file with its tree's mode, 100755 as
/// 0755 and 100644 as 0644, and each link whose target is in the tree as
/// that target's bytes and mode; the run's record keeps each mode (AEGIS
/// ADR-147 Update `tree-modes-and-links-2026-12-22`, L1, L2).
#[cfg(unix)]
#[tokio::test]
async fn a_runs_tree_holds_its_files_modes_and_its_links_dereferenced() {
    use std::os::unix::fs::PermissionsExt;
    const RUN_SH: &str = "#!/bin/sh\necho ok\n";
    let (materialize, blobs) = tree_of(&[
        ("README.md", "100644", README_BEFORE),
        ("scripts/run.sh", "100755", RUN_SH),
        ("CLAUDE.md", "120000", "README.md"),
        ("docs/run", "120000", "../scripts/run.sh"),
    ]);
    let started = start_answering(README_BEFORE, |answers| {
        answers.insert("trees.materialize".to_string(), materialize);
        answers.insert("blobs.get".to_string(), blobs);
    })
    .await;
    let (tree, root) = tree_volume(&started).await;

    let mode = |path: &str| {
        std::fs::metadata(root.join(path))
            .map(|m| m.permissions().mode() & 0o777)
            .ok()
    };
    assert_eq!(
        mode("scripts/run.sh"),
        Some(0o755),
        "run.sh is not executable"
    );
    assert_eq!(mode("README.md"), Some(0o644));
    assert_eq!(
        std::fs::read_to_string(root.join("CLAUDE.md"))
            .ok()
            .as_deref(),
        Some(README_BEFORE),
        "the link CLAUDE.md does not hold its target's bytes"
    );
    assert_eq!(mode("CLAUDE.md"), Some(0o644));
    assert_eq!(
        std::fs::read_to_string(root.join("docs/run"))
            .ok()
            .as_deref(),
        Some(RUN_SH),
        "the link docs/run does not hold its target's bytes"
    );
    assert_eq!(
        mode("docs/run"),
        Some(0o755),
        "docs/run does not keep its target's mode"
    );
    let blobs = tree["blobs"].as_array().cloned().unwrap_or_default();
    for (path, sha, mode) in [
        ("scripts/run.sh", sha256_hex(RUN_SH.as_bytes()), "100755"),
        ("docs/run", sha256_hex(RUN_SH.as_bytes()), "100755"),
        ("CLAUDE.md", sha256_hex(README_BEFORE.as_bytes()), "100644"),
    ] {
        assert!(
            blobs.contains(&json!({ "path": path, "sha256": sha, "mode": mode })),
            "the run's record does not keep {path} as {mode}: {blobs:?}"
        );
    }
}

/// ITEM-1418: a link whose target leaves the tree refuses the start with a
/// sentence naming the link and its target, before the run reaches
/// Temporal (AEGIS ADR-147 Update `tree-modes-and-links-2026-12-22`, L3).
#[tokio::test]
async fn a_link_leaving_the_tree_refuses_the_start_naming_it_and_its_target() {
    let (materialize, blobs) = tree_of(&[
        ("README.md", "100644", README_BEFORE),
        ("escape", "120000", "../../etc/passwd"),
    ]);
    let started = start_answering(README_BEFORE, |answers| {
        answers.insert("trees.materialize".to_string(), materialize);
        answers.insert("blobs.get".to_string(), blobs);
    })
    .await;

    let Err(refusal) = &started.answer else {
        panic!("a link leaving the tree was materialized");
    };
    let text = refusal.to_string();
    assert!(
        text.contains("'escape'")
            && text.contains("'../../etc/passwd'")
            && text.contains("leaves the tree"),
        "the refusal does not name the link and its target: {text}"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused start reached Temporal"
    );
}

/// Every tenant's own tier context, for a run no person started (AEGIS
/// ADR-169 D2), as these tests read it.
struct TenantTier;

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::run_context::TenantRunContexts for TenantTier {
    async fn tenant_context(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
    ) -> Result<String, String> {
        Ok("zaru-pro".to_string())
    }
}

// ===========================================================================
// AEGIS ADR-147 Update `issuer-mint-2026-12-22` (zaru ITEM-1342 D1, ruling
// (b)): a workload-started run's token, granted to the issuer itself
// ===========================================================================

/// The workload that starts a Carbon pipeline's run (AEGIS ADR-164 W6):
/// Carbon Forge's own session, which no person holds.
const WORKLOAD: &str = "workload-carbon-forge-pipelines";

/// The Carbon Forge user a token granted to the issuer itself acts as: the
/// linked issuer's principal (Carbon Forge ADR-0222 Update
/// `issuer-mint-2026-12-22`).
const ISSUER_PRINCIPAL: &str = "9e9e9e9e-0000-4000-8000-0000000000e1";

/// Carbon Forge's id of the pipeline run it dispatched the run for.
const PIPELINE_RUN: &str = "0d0d0d0d-0000-4000-8000-0000000000d3";

/// The grant a workload-started run's token is asked for: RFC 7523's JWT
/// bearer, the assertion being the run's SEAL mint attestation.
const JWT_BEARER: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// The tools Carbon Forge grants the issuer's own token, and no other: it
/// never writes or approves.
const ISSUER_GRANTABLE: [&str; 8] = [
    "cortex.ground",
    "trees.materialize",
    "blobs.get",
    "symbols.drift",
    "lanes.get",
    "lanes.export",
    "trees.get",
    "tokens.revoke_execution",
];

/// Carbon Forge's sentence for a grant it limits.
const LIMITED: &str = "Nothing was done; send the same call again.";

/// Carbon Forge's token endpoint, `POST /api/oauth/token`, answering every
/// grant with one status and body and recording each request's form.
struct TokenEndpoint {
    server: mockito::ServerGuard,
    _grants: Vec<mockito::Mock>,
    forms: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

impl TokenEndpoint {
    async fn answering(status: usize, body: Value) -> Self {
        let mut endpoint = Self::silent().await;
        endpoint.answer(status, body, None).await;
        endpoint
    }

    async fn silent() -> Self {
        Self {
            server: mockito::Server::new_async().await,
            _grants: Vec::new(),
            forms: Arc::default(),
        }
    }

    /// Answer grants with `status` and `body`: every one, or, with `limit`,
    /// that many, each told to wait that many seconds. Answers are given in
    /// the order they were added.
    async fn answer(&mut self, status: usize, body: Value, limit: Option<(usize, u64)>) {
        let seen = self.forms.clone();
        let mut grant = self
            .server
            .mock("POST", "/api/oauth/token")
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body_from_request(move |request| {
                let bytes = request.body().cloned().unwrap_or_default();
                let form = url::form_urlencoded::parse(&bytes).into_owned().collect();
                seen.lock().unwrap().push(form);
                body.to_string().into_bytes()
            });
        if let Some((times, seconds)) = limit {
            grant = grant
                .with_header("retry-after", &seconds.to_string())
                .expect(times);
        }
        self._grants.push(grant.create_async().await);
    }

    /// The endpoint asking `times` grants to wait `seconds` and be sent
    /// again, and giving every later one the token.
    async fn limiting(times: usize, seconds: u64) -> Self {
        let mut endpoint = Self::silent().await;
        let limited = json!({ "error": "rate_limited", "error_description": LIMITED });
        endpoint.answer(429, limited, Some((times, seconds))).await;
        endpoint.answer(200, granted(), None).await;
        endpoint
    }

    /// The deployment's origin, the attestation's audience.
    fn origin(&self) -> String {
        self.server.url()
    }

    fn forms(&self) -> Vec<HashMap<String, String>> {
        self.forms.lock().unwrap().clone()
    }
}

/// The token Carbon Forge grants the issuer for a lane run, as the wire
/// shape on zaru ITEM-1342 (w-mcf, 2026-12-22) answers it.
fn granted() -> Value {
    json!({
        "access_token": CHILD_TOKEN,
        "token_type": "Bearer",
        "expires_in": 3600,
        "scope": "cortex.ground trees.materialize blobs.get lanes.get tokens.revoke_execution",
        "token_id": CHILD_TOKEN_ID,
        "instance_id": INSTANCE_ID,
        "workspace_id": WORKSPACE,
        "user_id": ISSUER_PRINCIPAL,
        "tree_path": TREE_PATH,
        "lane_label": LANE,
        "attested": {
            "issuer": SEAL_ISSUER,
            "tenant": "consumer",
            "workflow_id": format!("{TREE_PATH}/ci"),
            "workflow_version": "c".repeat(64)
        },
        "tools": ["cortex.ground", "trees.materialize", "blobs.get", "lanes.get", "tokens.revoke_execution"],
        "expires_at": "2026-12-23T00:00:00.000Z"
    })
}

/// `carbon_pipeline` as Carbon Forge dispatches a `lane.updated` run of
/// the pipeline `ci` on `LANE` at its composition.
fn dispatched_lane_run() -> Value {
    json!({
        "carbon_pipeline": {
            "run_id": PIPELINE_RUN,
            "pipeline": "ci",
            "event": "lane.updated",
            "tree": TREE_PATH,
            "lane": LANE,
            "revision_id": null,
            "composition_hash": LANE_COMPOSITION,
            "seal_hash": "f".repeat(64),
        }
    })
}

/// The pipeline `ci` of `TREE_PATH` started by the workload with `input`,
/// on `LANE`, the node's tree server being the deployment `forge` serves.
async fn start_workload_run(forge: &TokenEndpoint, input: Value) -> Started {
    start_workload_run_answering(forge, input, |_| {}).await
}

/// [`start_workload_run`], Carbon Forge's answers changed by `answers`.
async fn start_workload_run_answering(
    forge: &TokenEndpoint,
    input: Value,
    answers: impl FnOnce(&mut HashMap<String, Answer>),
) -> Started {
    start_naming_as(
        pipeline_workflow("ci", &"c".repeat(64)),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "lane": LANE }),
        input,
        README_BEFORE,
        answers,
        Starter::Workload {
            origin: forge.origin(),
        },
    )
    .await
}

/// The mark of `LANE` as the run was recorded (Carbon SCM R5.17).
fn recorded_mark() -> Value {
    json!({ "rows": 3, "live": 2, "sequence": 3 })
}

/// [`dispatched_lane_run`] as Carbon Forge dispatches it since Carbon SCM
/// ADR-0044: with the trunk revision and the lane's mark the run was
/// recorded at.
fn recorded_lane_run(trunk_revision: &Value) -> Value {
    let mut input = dispatched_lane_run();
    input["carbon_pipeline"]["trunk_revision_id"] = trunk_revision.clone();
    input["carbon_pipeline"]["lane_mark"] = recorded_mark();
    input
}

/// `LANE` as `lanes.get` answers it over a trunk that moved: composed as
/// another hash and in conflict, its own mark `mark`.
fn lane_over_a_moved_trunk(mark: Value) -> Value {
    let mut lane = lane_open_at(LANE_COMPOSITION_MOVED);
    lane["landable"] = json!(false);
    lane["conflicts"] = json!([{ "entity_kind": "tree", "path": TREE_PATH, "reason": "no_match" }]);
    lane["lane_mark"] = mark;
    lane
}

/// The lane listed in two pages over `trunk_revision`, the second naming the
/// mark `second`; over any other revision, the conflict the trunk now makes.
fn two_pages_over(trunk_revision: Value, second: Value) -> Answer {
    Answer::by(move |args| {
        if args.get("trunk_revision_id") != Some(&trunk_revision) {
            return Answer::Result(json!({
                "path": TREE_PATH,
                "lane": { "label": LANE },
                "lane_mark": recorded_mark(),
                "conflict": { "conflicts": [{ "reason": "no_match" }] }
            }));
        }
        let mut page = materialized();
        // A lane of more than this tree composes as its other parts do now.
        page["composition_hash"] = json!(LANE_COMPOSITION_MOVED);
        page["lane_mark"] = recorded_mark();
        if args["offset"].as_u64().unwrap_or(0) == 0 {
            page["next_offset"] = json!(1);
        } else {
            page["entries"][0]["path"] = json!("second.md");
            page["lane_mark"] = second.clone();
        }
        Answer::Result(page)
    })
}

/// The refusal of `started`, which reached neither Temporal nor the store.
async fn refusal_before_any_step(started: &Started) -> String {
    let Err(refusal) = &started.answer else {
        panic!("the run started");
    };
    assert!(
        started.temporal.is_empty(),
        "a refused run reached Temporal"
    );
    assert!(
        started
            .executions
            .find_active_for_tenant(&started.tenant)
            .await
            .unwrap()
            .is_empty(),
        "a refused run was persisted"
    );
    format!("{refusal:#}")
}

/// Carbon SCM ADR-0044 D3, D4: every page of a recorded lane run is read
/// over the trunk revision its dispatch names, so a trunk that moves, before
/// the start or between two pages, refuses nothing, and the run holds the
/// files it was recorded with. A tree the trunk did not hold is revision
/// null, and is named so.
#[tokio::test]
async fn a_recorded_lane_run_starts_with_its_recorded_files_though_the_trunk_moved() {
    for trunk_revision in [json!(REVISION), Value::Null] {
        let forge = TokenEndpoint::answering(200, granted()).await;
        let pages = two_pages_over(trunk_revision.clone(), recorded_mark());
        let input = recorded_lane_run(&trunk_revision);
        let started = start_workload_run_answering(&forge, input, |answers| {
            answers.insert("trees.materialize".to_string(), pages);
            answers.insert(
                "lanes.get".to_string(),
                Answer::Result(lane_over_a_moved_trunk(recorded_mark())),
            );
        })
        .await;
        if let Err(refusal) = &started.answer {
            panic!("a moved trunk refused a recorded lane run: {refusal:#}");
        }
        let run = run_of(&started);
        let reads: Vec<Value> = calls_of(&started.calls)
            .into_iter()
            .filter(|(tool, _)| tool == "trees.materialize")
            .map(|(_, arguments)| arguments)
            .collect();
        assert_eq!(reads.len(), 2, "the tree was not read in its two pages");
        for read in &reads {
            assert_eq!(read["lane"].as_str(), Some(LANE));
            assert_eq!(read.get("trunk_revision_id"), Some(&trunk_revision));
        }
        let persisted = started
            .executions
            .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
            .await
            .unwrap()
            .expect("the run was persisted");
        let tree = &persisted.input["trees"][0];
        assert_eq!(
            tree["composition_hash"].as_str(),
            Some(LANE_COMPOSITION),
            "the record does not name the composition Carbon Forge dispatched"
        );
        assert_eq!(tree["recorded"]["lane_mark"], recorded_mark());
        assert_eq!(tree["recorded"]["trunk_revision_id"], trunk_revision);
        let paths: Vec<&str> = tree["blobs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|blob| blob["path"].as_str())
            .collect();
        assert_eq!(paths, ["README.md", "second.md"]);
    }
}

/// Carbon SCM ADR-0044 D4, reason 1: a lane whose mark is another refuses
/// the run, whether the lane was read before the tree, with a page of it or
/// after it, and the sentence says what the lane held and holds.
#[tokio::test]
async fn a_lane_that_changed_after_the_run_was_recorded_refuses_it() {
    let changed = json!({ "rows": 5, "live": 4, "sequence": 4 });
    let stands = || lane_over_a_moved_trunk(recorded_mark());
    let moved = || lane_over_a_moved_trunk(changed.clone());
    for (when, lanes, second) in [
        ("before", vec![moved()], recorded_mark()),
        ("between two pages", vec![stands()], changed.clone()),
        ("after", vec![stands(), moved()], recorded_mark()),
    ] {
        let forge = TokenEndpoint::answering(200, granted()).await;
        let input = recorded_lane_run(&json!(REVISION));
        let started = start_workload_run_answering(&forge, input, |answers| {
            let pages = two_pages_over(json!(REVISION), second);
            answers.insert("trees.materialize".to_string(), pages);
            answers.insert("lanes.get".to_string(), Answer::sequence(lanes));
        })
        .await;
        let text = refusal_before_any_step(&started).await;
        let sentence = format!("Lane {LANE} changed after this run was recorded: it held 3 rows up to sequence 3, and now holds 5 up to 4. Nothing was started; run the pipeline again for the lane as it is now.");
        assert!(text.contains(&sentence), "{when}: {text}");
    }
}

/// A patch dropped from the lane leaves its rows and its last sequence, and
/// takes one of those that compose.
#[tokio::test]
async fn a_lane_that_dropped_a_patch_after_the_run_was_recorded_refuses_it() {
    let forge = TokenEndpoint::answering(200, granted()).await;
    let input = recorded_lane_run(&json!(REVISION));
    let started = start_workload_run_answering(&forge, input, |answers| {
        let dropped = json!({ "rows": 3, "live": 1, "sequence": 3 });
        answers.insert(
            "lanes.get".to_string(),
            Answer::Result(lane_over_a_moved_trunk(dropped)),
        );
    })
    .await;
    let text = refusal_before_any_step(&started).await;
    assert!(
        text.contains("2 of its 3 rows were live, and now 1 are"),
        "{text}"
    );
}

/// Carbon SCM ADR-0044 D4, reason 2.
#[tokio::test]
async fn a_recorded_lane_run_is_refused_when_its_lane_closed_while_the_tree_was_read() {
    let forge = TokenEndpoint::answering(200, granted()).await;
    let input = recorded_lane_run(&json!(REVISION));
    let started = start_workload_run_answering(&forge, input, |answers| {
        let mut landed = lane_over_a_moved_trunk(recorded_mark());
        landed["status"] = json!("landed");
        answers.insert(
            "trees.materialize".to_string(),
            two_pages_over(json!(REVISION), recorded_mark()),
        );
        answers.insert(
            "lanes.get".to_string(),
            Answer::sequence([lane_over_a_moved_trunk(recorded_mark()), landed]),
        );
    })
    .await;
    let text = refusal_before_any_step(&started).await;
    assert!(text.contains(LANE) && text.contains("landed"), "{text}");
}

/// Carbon SCM ADR-0044 D4, reason 3: Carbon Forge's own sentence.
#[tokio::test]
async fn a_recorded_lane_run_whose_trunk_revision_cannot_be_read_is_refused() {
    const REFUSAL: &str = "Revision 4242 of the tree cannot be read.";
    let forge = TokenEndpoint::answering(200, granted()).await;
    let input = recorded_lane_run(&json!(REVISION));
    let started = start_workload_run_answering(&forge, input, |answers| {
        answers.insert(
            "lanes.get".to_string(),
            Answer::Result(lane_over_a_moved_trunk(recorded_mark())),
        );
        answers.insert(
            "trees.materialize".to_string(),
            Answer::RemoteError(REFUSAL.to_string()),
        );
    })
    .await;
    let text = refusal_before_any_step(&started).await;
    assert!(text.contains(REFUSAL), "{text}");
}

/// ADR-147 Update `issuer-mint-2026-12-22`: a run a workload starts acts as
/// the workload, with no person mapped (ADR-164 Updates, 2026-12-17), so no
/// binding reaches Carbon Forge for it. Its token is granted to the issuer
/// itself: the run's SEAL mint attestation, naming the pipeline run Carbon
/// Forge dispatched and the lane and composition it dispatched it on, is the
/// assertion of an RFC 7523 grant at Carbon Forge's token endpoint. Every
/// Carbon Forge call of the run, the lane's re-pin included, then carries
/// that token, and the run materializes its tree.
#[tokio::test]
async fn a_workload_started_run_mints_and_materializes_its_tree() {
    let forge = TokenEndpoint::answering(200, granted()).await;
    let started = start_workload_run(&forge, dispatched_lane_run()).await;
    let run = run_of(&started);

    let forms = forge.forms();
    assert_eq!(
        forms.len(),
        1,
        "the run's token was not granted once: {forms:?}"
    );
    let form = &forms[0];
    let field = |name: &str| form.get(name).map(String::as_str);
    assert_eq!(field("grant_type"), Some(JWT_BEARER));
    assert_eq!(field("workspace_id"), Some(WORKSPACE));
    assert_eq!(field("lifetime_seconds"), Some("86400"));
    let scope: Vec<&str> = field("scope").unwrap_or_default().split(' ').collect();
    for tool in [
        "cortex.ground",
        "trees.materialize",
        "blobs.get",
        "lanes.get",
        "tokens.revoke_execution",
    ] {
        assert!(
            scope.contains(&tool),
            "the grant's scope does not name {tool}: {scope:?}"
        );
    }
    assert!(
        !scope.contains(&"lanes.export"),
        "ITEM-2487: the grant asks for a tool the run never calls: {scope:?}"
    );
    assert!(
        scope.iter().all(|tool| ISSUER_GRANTABLE.contains(tool)),
        "the grant asks for a tool Carbon Forge never grants the issuer: {scope:?}"
    );

    let Some(assertion) = field("assertion") else {
        panic!("the grant carries no assertion: {form:?}");
    };
    let header = jsonwebtoken::decode_header(assertion).expect("the assertion is a compact JWS");
    assert_eq!(header.typ.as_deref(), Some("seal-mint+jwt"));
    let origin = forge.origin();
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_issuer(&[SEAL_ISSUER]);
    validation.set_audience(&[origin.as_str()]);
    let claims: Value = jsonwebtoken::decode::<Value>(
        assertion,
        &jsonwebtoken::DecodingKey::from_rsa_pem(SEAL_PUBLIC_PEM.as_bytes()).unwrap(),
        &validation,
    )
    .expect("the assertion does not verify with the SEAL key, from the SEAL issuer to the deployment's origin")
    .claims;
    assert_eq!(claims["tenant_id"].as_str(), Some(started.tenant.as_str()));
    assert_eq!(claims["exec_id"].as_str(), Some(run.to_string().as_str()));
    let dispatched = format!("{TREE_PATH}/ci");
    assert_eq!(claims["workflow_id"].as_str(), Some(dispatched.as_str()));
    assert_eq!(
        claims["workflow_version"].as_str(),
        Some("c".repeat(64).as_str())
    );
    assert_eq!(claims["tree"].as_str(), Some(TREE_PATH));
    assert_eq!(claims["lane"].as_str(), Some(LANE));
    assert_eq!(
        claims["composition_hash"].as_str(),
        Some(LANE_COMPOSITION),
        "the assertion does not name the composition Carbon Forge dispatched the run at: {claims}"
    );
    assert_eq!(
        claims["pipeline_run"].as_str(),
        Some(PIPELINE_RUN),
        "the assertion does not name the pipeline run Carbon Forge dispatched: {claims}"
    );

    let calls = started.calls.lock().unwrap().clone();
    let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
    assert!(
        !tools.contains(&"tokens.mint_execution"),
        "a workload-started run was minted for with a person's binding: {tools:?}"
    );
    for call in &calls {
        assert_eq!(
            call.credential.as_ref().map(|c| c.value.as_str()),
            Some(CHILD_TOKEN),
            "{} did not carry the token granted to the issuer",
            call.tool
        );
    }
    let at = |tool: &str| tools.iter().position(|t| *t == tool);
    let last = |tool: &str| tools.iter().rposition(|t| *t == tool);
    assert!(
        at("lanes.export").is_none(),
        "ITEM-2487: the start had the lane's whole diff built for its composition: {tools:?}"
    );
    let (Some(open), Some(materialize), Some(reread)) =
        (at("lanes.get"), at("trees.materialize"), last("lanes.get"))
    else {
        panic!("the lane was not re-pinned with the run's token, materialized and checked again: {tools:?}");
    };
    assert!(
        open < materialize && materialize < reread,
        "AEGIS ADR-149 C2: the lane's composition was not read before the tree and again after it: {tools:?}"
    );
    assert!(
        started
            .binding
            .children
            .lock()
            .unwrap()
            .contains_key(&(WORKLOAD.to_string(), run)),
        "X3: the granted token was not kept for the run"
    );

    let persisted = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run was persisted");
    let tree = &persisted.input["trees"][0];
    assert_eq!(tree["lane"].as_str(), Some(LANE));
    assert_eq!(tree["composition_hash"].as_str(), Some(LANE_COMPOSITION));
    assert!(
        tree["volume_id"].is_string(),
        "the run's tree names no volume: {tree}"
    );
}

/// The release the runs below are on.
const RELEASE: i64 = 5;

/// The digest of the files `RELEASE` was sealed with.
fn release_manifest() -> String {
    "d".repeat(64)
}

/// `carbon_pipeline` as Carbon Forge dispatches a `release.made` run of the
/// pipeline `ci` on `RELEASE`: it names no lane and no revision.
fn dispatched_release_run() -> Value {
    json!({
        "carbon_pipeline": {
            "run_id": PIPELINE_RUN,
            "pipeline": "ci",
            "event": "release.made",
            "tree": TREE_PATH,
            "lane": null,
            "revision_id": null,
            "composition_hash": "e".repeat(64),
            "seal_hash": "f".repeat(64),
            "manifest_sha256": release_manifest(),
            "release": RELEASE,
        }
    })
}

/// `RELEASE` listed in two pages, the fields of `second` changed on the
/// second. A read that names no release is refused.
fn release_in_two_pages(second: Value) -> Answer {
    Answer::by(move |args| {
        if args["release"].as_i64() != Some(RELEASE) {
            return Answer::RemoteError("The read named no release.".to_string());
        }
        let mut page = materialized();
        page.as_object_mut().unwrap().remove("revision_id");
        page["base_revision_id"] = json!(REVISION);
        page["release"] = json!({ "number": RELEASE, "status": "released" });
        page["manifest_sha256"] = json!(release_manifest());
        if args["offset"].as_u64().unwrap_or(0) == 0 {
            page["next_offset"] = json!(1);
        } else {
            page["entries"][0]["path"] = json!("second.md");
            for (field, value) in second.as_object().unwrap() {
                page[field.as_str()] = value.clone();
            }
        }
        Answer::Result(page)
    })
}

/// The pipeline `ci` of `TREE_PATH` started by the workload with `input`, on
/// `RELEASE`, its listing answered by `pages`.
async fn start_release_run(forge: &TokenEndpoint, input: Value, pages: Answer) -> Started {
    start_naming_as(
        pipeline_workflow("ci", &"c".repeat(64)),
        json!({ "workspace": WORKSPACE, "path": TREE_PATH, "release": RELEASE }),
        input,
        README_BEFORE,
        |answers| {
            answers.insert("trees.materialize".to_string(), pages);
        },
        Starter::Workload {
            origin: forge.origin(),
        },
    )
    .await
}

/// Carbon SCM R12.11a: a run on a release reads the tree at the release,
/// every page of it, and its record names the release and the files it was
/// sealed with. The grant names the run's own lane and no composition, as
/// for any run that is on no lane.
#[tokio::test]
async fn a_run_on_a_release_reads_every_page_of_the_tree_at_that_release() {
    let forge = TokenEndpoint::answering(200, granted()).await;
    let pages = release_in_two_pages(json!({}));
    let started = start_release_run(&forge, dispatched_release_run(), pages).await;
    let run = run_of(&started);

    let calls = calls_of(&started.calls);
    let reads: Vec<&Value> = calls
        .iter()
        .filter(|(tool, _)| tool == "trees.materialize")
        .map(|(_, arguments)| arguments)
        .collect();
    assert_eq!(reads.len(), 2, "the tree was not read in its two pages");
    for read in reads {
        assert_eq!(read["release"].as_i64(), Some(RELEASE));
        for other in ["lane", "revision_id", "trunk_revision_id"] {
            assert_eq!(read.get(other), None, "{other}: {read}");
        }
    }
    assert!(!calls.iter().any(|(tool, _)| tool == "lanes.get"));

    let forms = forge.forms();
    assert_eq!(forms.len(), 1, "the run's token was not granted once");
    let claims = forms[0]["assertion"].split('.').nth(1).unwrap();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .unwrap();
    let claims: Value = serde_json::from_slice(&claims).unwrap();
    assert_eq!(claims["pipeline_run"].as_str(), Some(PIPELINE_RUN));
    assert_eq!(claims["lane"].as_str(), Some(lane_of(run).as_str()));
    assert!(claims["composition_hash"].is_null(), "{claims}");

    let persisted = started
        .executions
        .find_by_id_for_tenant(&started.tenant, ExecutionId(run))
        .await
        .unwrap()
        .expect("the run was persisted");
    let tree = &persisted.input["trees"][0];
    assert_eq!(tree["release"].as_i64(), Some(RELEASE));
    assert_eq!(tree["manifest_sha256"], json!(release_manifest()));
    assert!(tree.get("revision").is_none() && tree.get("lane").is_none());
    let paths: Vec<&str> = tree["blobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|blob| blob["path"].as_str())
        .collect();
    assert_eq!(paths, ["README.md", "second.md"]);
}

/// The same: a page that answers another release, a candidate, other files
/// than the release was sealed with, or no release at all refuses the run
/// before its first step.
#[tokio::test]
async fn a_page_that_is_not_the_runs_release_refuses_it() {
    for (second, named) in [
        (
            json!({ "release": { "number": 6, "status": "released" } }),
            "release 5",
        ),
        (
            json!({ "release": { "number": RELEASE, "status": "candidate" } }),
            "not released",
        ),
        (json!({ "release": null }), "release 5"),
        (
            json!({ "manifest_sha256": "0".repeat(64) }),
            "manifest_sha256",
        ),
        (json!({ "manifest_sha256": null }), "manifest_sha256"),
    ] {
        let forge = TokenEndpoint::answering(200, granted()).await;
        let pages = release_in_two_pages(second.clone());
        let started = start_release_run(&forge, dispatched_release_run(), pages).await;
        let text = refusal_before_any_step(&started).await;
        assert!(text.contains(named), "{second}: {text}");
    }
}

/// A tree at another release than Carbon Forge dispatched the run on, or a
/// dispatch that names no manifest, is refused before any grant.
#[tokio::test]
async fn a_release_carbon_forge_did_not_dispatch_is_refused_before_any_grant() {
    let mut other = dispatched_release_run();
    other["carbon_pipeline"]["release"] = json!(6);
    let mut bare = dispatched_release_run();
    bare["carbon_pipeline"]["manifest_sha256"] = Value::Null;
    for (input, named) in [(other, "release 5"), (bare, "manifest_sha256")] {
        let forge = TokenEndpoint::answering(200, granted()).await;
        let pages = release_in_two_pages(json!({}));
        let started = start_release_run(&forge, input, pages).await;
        let text = refusal_before_any_step(&started).await;
        assert!(text.contains(named), "{text}");
        assert!(
            forge.forms().is_empty(),
            "a refused run was granted a token"
        );
    }
}

/// A grant Carbon Forge refuses refuses the run at its start with Carbon
/// Forge's own sentence, before anything is persisted or materialized.
#[tokio::test]
async fn a_refused_grant_refuses_the_workload_started_run_with_carbon_forges_sentence() {
    const REFUSAL: &str =
        "The pipeline run this attestation names is not queued, dispatched or running.";
    let forge = TokenEndpoint::answering(
        400,
        json!({ "error": "invalid_grant", "error_description": REFUSAL }),
    )
    .await;
    let started = start_workload_run(&forge, dispatched_lane_run()).await;
    let Err(refusal) = &started.answer else {
        panic!("a run whose grant was refused started");
    };
    assert!(
        format!("{refusal:#}").contains(REFUSAL),
        "the run was not refused with Carbon Forge's sentence: {refusal:#}"
    );
    assert!(
        started
            .executions
            .find_active_for_tenant(&started.tenant)
            .await
            .unwrap()
            .is_empty(),
        "a run whose grant was refused was persisted"
    );
    assert!(
        started.temporal.is_empty(),
        "a refused run reached Temporal"
    );
    assert!(
        calls_of(&started.calls).is_empty(),
        "a run whose grant was refused reached Carbon Forge's tools"
    );
}

/// A grant Carbon Forge limits, naming the seconds to wait, is sent again
/// with the same assertion, which a limited grant does not use up, and the
/// run starts. A run whose start was answered before has no caller left to
/// start it again.
#[tokio::test]
async fn a_limited_grant_is_asked_for_again_with_the_same_assertion_and_the_run_starts() {
    let forge = TokenEndpoint::limiting(2, 1).await;
    let began = std::time::Instant::now();
    let started = start_workload_run(&forge, dispatched_lane_run()).await;
    run_of(&started);
    let forms = forge.forms();
    assert_eq!(forms.len(), 3, "two limited grants and the one given");
    assert!(
        forms.iter().all(|form| form == &forms[0]),
        "the grant was not sent again as it was"
    );
    assert!(
        began.elapsed() >= std::time::Duration::from_secs(2),
        "the grant did not wait as long as it was asked to"
    );
}

/// A wait longer than a start may take is not waited for: the start fails
/// at once as one that can succeed later, in Carbon Forge's sentence.
#[tokio::test]
async fn a_grant_limited_for_too_long_fails_the_start_as_one_that_can_pass() {
    let forge = TokenEndpoint::limiting(1, 600).await;
    let started = start_workload_run(&forge, dispatched_lane_run()).await;
    assert!(host_did_not_answer(&started), "{:?}", started.answer);
    assert!(format!("{:?}", started.answer).contains(LIMITED));
    assert_eq!(forge.forms().len(), 1, "the grant was asked for again");
}

/// A workload starts a run that reaches its tree only as the Carbon
/// pipeline run Carbon Forge dispatched: one naming no
/// `carbon_pipeline.run_id` is refused before any grant is asked for.
#[tokio::test]
async fn a_workload_started_run_naming_no_dispatched_pipeline_run_is_refused_before_any_grant() {
    let forge = TokenEndpoint::answering(200, granted()).await;
    let started = start_workload_run(
        &forge,
        json!({
            "carbon_pipeline": {
                "event": "lane.updated",
                "tree": TREE_PATH,
                "lane": LANE,
                "composition_hash": LANE_COMPOSITION,
            }
        }),
    )
    .await;
    let Err(refusal) = &started.answer else {
        panic!("a workload-started run naming no dispatched pipeline run started");
    };
    assert!(
        format!("{refusal:#}").contains("carbon_pipeline.run_id"),
        "the refusal does not name what the run lacks: {refusal:#}"
    );
    assert!(forge.forms().is_empty(), "a grant was asked for");
    assert!(
        calls_of(&started.calls).is_empty(),
        "the run reached Carbon Forge's tools"
    );
}

/// The run's end revokes the granted token through the token itself, since
/// no binding minted it, and deletes its secret (X4).
#[tokio::test]
async fn a_workload_started_runs_token_revokes_itself_at_the_end() {
    let forge = TokenEndpoint::answering(200, granted()).await;
    let started = start_workload_run(&forge, dispatched_lane_run()).await;
    let run = run_of(&started);
    let before = started.calls.lock().unwrap().len();
    complete(&started, run).await;
    let calls = started.calls.lock().unwrap().clone();
    let revokes: Vec<_> = calls[before..]
        .iter()
        .filter(|call| call.tool == "tokens.revoke_execution")
        .collect();
    assert_eq!(
        revokes.len(),
        1,
        "X4: the granted token was not revoked once"
    );
    assert_eq!(
        revokes[0].credential.as_ref().map(|c| c.value.as_str()),
        Some(CHILD_TOKEN),
        "X4: the granted token was not revoked through itself"
    );
    let revoked: Value = serde_json::from_str(&revokes[0].arguments_json).unwrap();
    assert_eq!(revoked["token_id"].as_str(), Some(CHILD_TOKEN_ID));
    assert!(
        !started
            .binding
            .children
            .lock()
            .unwrap()
            .contains_key(&(WORKLOAD.to_string(), run)),
        "X4: the granted token's secret was not deleted"
    );
}
