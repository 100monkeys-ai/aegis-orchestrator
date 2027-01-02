//! A workflow's `tool_call` (AEGIS ADR-157 D11) that waited for its person's
//! answer (ADR-126), from the step to the request the gateway receives.

use super::*;
use crate::application::credential_service::ToolCredentialSource;
use crate::application::profile_service::{ProfileAdmission, ProfileError, RunProfiles};
use crate::application::tool_approval_service::ApprovedCallRunner;
use crate::domain::execution::ExecutionStatus;
use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository};
use crate::domain::tool_approval::{
    RequestFields, RequestPage, ToolApprovalRepository, ToolApprovalRequest, ToolApprovalStatus,
};
use crate::domain::workflow::{StateName, WorkflowExecution, WorkflowExecutionEventRecord};

#[path = "answered_agent_call_tests.rs"]
mod answered_agent_call_tests;
#[path = "step_profile_tests.rs"]
mod step_profile_tests;

/// The security context the platform's own calls are stored under.
const PLATFORM_CONTEXT: &str = "aegis-system-operator";
/// The one a workflow's `tool_call` is stored under.
const STEP_CONTEXT: &str = "aegis-system-workflow-tool-call";
const RUN_TOKEN: &str = "Mk15-token-of-the-run";

/// A profile of `USER`: the `github` connection it names, if any, and its
/// list of tools.
#[derive(Clone)]
pub(super) struct Named {
    pub(super) id: uuid::Uuid,
    pub(super) connection: Option<CredentialBindingId>,
    pub(super) tools: Vec<&'static str>,
}

/// `USER`'s profiles, which a test may change while a card waits.
#[derive(Default)]
pub(super) struct Profiles(StdMutex<Vec<Named>>);

impl Profiles {
    pub(super) fn set(&self, profiles: Vec<Named>) {
        *self.0.lock().unwrap() = profiles;
    }

    fn of(&self, person: Option<&str>, id: uuid::Uuid) -> Result<Named, ProfileError> {
        let profiles = self.0.lock().unwrap();
        match profiles.iter().find(|profile| profile.id == id) {
            Some(profile) if person == Some(USER) => Ok(profile.clone()),
            _ => Err(ProfileError::NotFound),
        }
    }
}

#[async_trait]
impl RunProfiles for Profiles {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        let mut contexts = serde_json::Map::new();
        if let Some(connection) = self.of(person, id)?.connection {
            contexts.insert(GITHUB.to_string(), json!([connection.0.to_string()]));
        }
        Ok(contexts)
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        let profile = self.of(person, id)?;
        Ok(ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(
                profile
                    .tools
                    .iter()
                    .map(|tool| crate::domain::profile::ToolPattern::parse(tool).unwrap())
                    .collect(),
            ),
            families: profile
                .connection
                .map(|_| GITHUB.to_string())
                .into_iter()
                .collect(),
        })
    }
    async fn owner_of(&self, _: &TenantId, id: uuid::Uuid) -> Option<String> {
        self.of(Some(USER), id).ok().map(|_| USER.to_string())
    }
    async fn name_of(&self, _: &TenantId, person: Option<&str>, id: uuid::Uuid) -> Option<String> {
        self.of(person, id).ok().map(|_| "triage".to_string())
    }
}

/// A call the gateway received: its tool, its credential, its arguments.
type Sent = (String, String, Value);

/// `USER` with two `github` connections, whose tools wait for an answer, and
/// the workflow runs they started.
struct World {
    stub: StubGateway,
    h: Harness,
    vault: Vault,
    approvals: Approvals,
    runs: Arc<crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository>,
    profiles: Arc<Profiles>,
    /// The older connection; the newer one is granted to every agent.
    chosen: CredentialBindingId,
    _shutdown: oneshot::Sender<()>,
}

impl World {
    async fn new() -> Self {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let (mut h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
        let mut platform = security_context(&["*"]);
        platform.name = PLATFORM_CONTEXT.to_string();
        h.service
            .security_context_repo
            .save(platform)
            .await
            .unwrap();
        let chosen = github_bindings(&vault, &h.tenant).await;
        let runs = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        let profiles = Arc::new(Profiles::default());
        h.service = h
            .service
            .with_workflow_execution_repo(runs.clone())
            .with_profiles(profiles.clone());
        Self {
            stub,
            h,
            vault,
            approvals,
            runs,
            profiles,
            chosen,
            _shutdown: shutdown,
        }
    }

    /// A run of `USER`'s with `input`.
    async fn run(&self, input: Value) -> uuid::Uuid {
        let run = crate::domain::workflow::WorkflowExecution {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            id: ExecutionId::new(),
            workflow_id: crate::domain::workflow::WorkflowId::new(),
            tenant_id: self.h.tenant.clone(),
            status: crate::domain::execution::ExecutionStatus::Running,
            current_state: crate::domain::workflow::StateName::new("CALL").unwrap(),
            blackboard: crate::domain::workflow::Blackboard::new(),
            input,
            state_outputs: HashMap::new(),
            final_output: None,
            started_at: chrono::Utc::now(),
            last_transition_at: chrono::Utc::now(),
            initiating_user_sub: Some(USER.to_string()),
            initiating_identity_kind: None,
            security_context_name: PLATFORM_CONTEXT.to_string(),
            parent_execution_id: None,
            running_states: Vec::new(),
            edge_id: None,
        };
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            self.runs.as_ref(),
            &self.h.tenant,
            &run,
        )
        .await
        .unwrap();
        run.id.0
    }

    /// Keep `RUN_TOKEN` as the execution token of `USER`'s `run`.
    async fn give_token(&self, run: uuid::Uuid) {
        self.give_token_of(USER, run).await;
    }

    /// The same, of a run that `sub` started.
    async fn give_token_of(&self, sub: &str, run: uuid::Uuid) {
        let token = crate::domain::execution_token::ExecutionToken {
            token_id: uuid::Uuid::new_v4().to_string(),
            secret: crate::domain::secrets::SensitiveString::new(RUN_TOKEN),
            user_id: uuid::Uuid::new_v4().to_string(),
        };
        self.vault
            .service
            .store_execution_token(&self.h.tenant, sub, run, &token)
            .await
            .unwrap();
    }

    /// `run`'s record, now of `status`.
    async fn set_status(&self, run: ExecutionId, status: ExecutionStatus) {
        let mut record = self
            .runs
            .find_by_id_for_tenant(&self.h.tenant, run)
            .await
            .unwrap()
            .expect("the run is kept");
        record.status = status;
        self.runs
            .save_for_tenant(&self.h.tenant, &record)
            .await
            .unwrap();
    }

    /// The input of a run that chose the older connection.
    fn choosing(&self) -> Value {
        json!({ "contexts": { GITHUB: self.chosen.0.to_string() } })
    }

    /// `run`'s card, once it waits; `None` when it raises none.
    async fn card(&self, run: uuid::Uuid) -> Option<ToolApprovalRequest> {
        for _ in 0..200 {
            let rows = self
                .approvals
                .1
                .list_requests_for_user(
                    &self.h.tenant,
                    USER,
                    false,
                    Some(ToolApprovalStatus::Pending),
                    RequestPage::ALL,
                    RequestFields::Whole,
                )
                .await
                .unwrap();
            if let Some(row) = rows.into_iter().find(|row| row.execution_id.0 == run) {
                return Some(row);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        None
    }

    /// `run`'s `tool_call` of `PUSH_FILES` with `args`, answered "once" after
    /// `meanwhile`: whether the step succeeded, its sentence, and its card.
    async fn step(
        &self,
        run: uuid::Uuid,
        args: &Value,
        meanwhile: impl FnOnce(),
    ) -> (bool, String, Option<ToolApprovalRequest>) {
        let step = json!({ "tool": PUSH_FILES, "args": args }).to_string();
        let step = self
            .h
            .service
            .run_host_action(&self.h.tenant, run, None, "tool_call", &step);
        let answer = async {
            let card = self.card(run).await?;
            meanwhile();
            approve_once(&self.h, &self.approvals, &card).await;
            Some(card)
        };
        let (step, card) = tokio::join!(step, answer);
        (step.ok, step.sentence.unwrap_or_default(), card)
    }

    fn sent(&self) -> Vec<Sent> {
        let received = self.stub.received.lock().unwrap();
        received
            .tools
            .iter()
            .map(|call| {
                let credential = call.credential.as_ref().map(|c| c.value.clone());
                (
                    call.tool.clone(),
                    credential.unwrap_or_default(),
                    serde_json::from_str(&call.arguments_json).unwrap(),
                )
            })
            .collect()
    }
}

/// The step is run as its run's: with the connection the run chose, the older
/// of two, and exactly the arguments the step names. Its card names that
/// connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_calls_with_its_runs_connection_and_its_own_arguments() {
    let w = World::new().await;
    let run = w.run(w.choosing()).await;
    let args = json!({ "repo": "web", "files": [{ "path": "a", "text": "{\"b\": 1}" }] });

    let (ok, sentence, card) = w.step(run, &args, || {}).await;

    assert!(ok, "{sentence}");
    assert_eq!(
        w.sent(),
        vec![("push_files".to_string(), GITHUB_CHOSEN.to_string(), args)]
    );
    let card = card.expect("the step asks");
    assert_eq!(
        w.h.service.connections_of(&card).await,
        Some(vec![w.chosen]),
        "the card names another connection than the call has"
    );
}

/// A run that chose no connection for the server reaches none of its
/// person's, after an answer as before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_of_a_run_that_chose_no_connection_sends_nothing() {
    let w = World::new().await;
    for input in [json!({}), json!({ "contexts": { GITHUB: null } })] {
        let run = w.run(input.clone()).await;
        let (ok, _, card) = w.step(run, &json!({}), || {}).await;
        assert!(!ok, "{input}: the step succeeded");
        assert!(card.is_some(), "{input}: the step did not ask");
        assert_eq!(w.sent(), vec![], "{input}");
    }
}

/// A call of the run's tree server carries the run's own token, never a
/// connection of the person's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_on_the_tree_server_carries_the_runs_token() {
    let mut w = World::new().await;
    w.h.service = w.h.service.with_run_tree_server(GITHUB);
    let run = w.run(w.choosing()).await;
    w.give_token(run).await;
    let args = json!({ "path": "notes" });

    let (ok, sentence, _) = w.step(run, &args, || {}).await;

    assert!(ok, "{sentence}");
    assert_eq!(
        w.sent(),
        vec![("push_files".to_string(), RUN_TOKEN.to_string(), args)]
    );
}

/// A run on one profile bounded by another starts with the connections both
/// name. One that the bound left out is not used after an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_keeps_to_the_connections_a_bounding_profile_left() {
    let w = World::new().await;
    let (own, bound) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    w.profiles.set(vec![
        Named {
            id: own,
            connection: Some(w.chosen),
            tools: vec!["github.*"],
        },
        Named {
            id: bound,
            connection: None,
            tools: vec!["github.*"],
        },
    ]);
    let run = w
        .run(json!({
            "contexts": {},
            "profile": own.to_string(),
            "profile_bounds": [bound.to_string()],
        }))
        .await;

    let (ok, _, _) = w.step(run, &json!({}), || {}).await;

    assert!(!ok, "the step succeeded");
    assert_eq!(w.sent(), vec![]);
}

/// Every profile of the run lists the tool when the call is made, not only
/// when its card was: a tool taken off either list meanwhile is not called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_calls_only_a_tool_every_profile_of_its_run_lists() {
    let w = World::new().await;
    let (own, bound) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let named = |id: uuid::Uuid, tools: Vec<&'static str>| Named {
        id,
        connection: Some(w.chosen),
        tools,
    };
    let (all, reads) = (vec!["github.*"], vec!["github.get_file"]);
    let mut input = w.choosing();
    input["profile"] = json!(own.to_string());
    input["profile_bounds"] = json!([bound.to_string()]);

    for (of_own, of_bound) in [(&reads, &all), (&all, &reads)] {
        w.profiles
            .set(vec![named(own, all.clone()), named(bound, all.clone())]);
        let run = w.run(input.clone()).await;
        let (ok, sentence, card) = w
            .step(run, &json!({}), || {
                w.profiles.set(vec![
                    named(own, of_own.clone()),
                    named(bound, of_bound.clone()),
                ])
            })
            .await;
        assert!(card.is_some(), "the step did not ask: {sentence}");
        assert!(!ok, "the step succeeded");
        assert_eq!(w.sent(), vec![]);
    }

    w.profiles
        .set(vec![named(own, all.clone()), named(bound, all.clone())]);
    let run = w.run(input).await;
    let (ok, sentence, _) = w.step(run, &json!({}), || {}).await;
    assert!(ok, "{sentence}");
    assert_eq!(w.sent().len(), 1);
}

/// The connections are asked for again when the call is made: one that either
/// profile of the run no longer holds, whether it holds none or another now,
/// is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_uses_only_a_connection_every_profile_of_its_run_still_holds() {
    let w = World::new().await;
    let (own, bound) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let named = |id: uuid::Uuid, connection: Option<CredentialBindingId>| Named {
        id,
        connection,
        tools: vec!["github.*"],
    };
    let held = Some(w.chosen);
    let another = Some(CredentialBindingId(uuid::Uuid::new_v4()));
    let mut input = w.choosing();
    input["profile"] = json!(own.to_string());
    input["profile_bounds"] = json!([bound.to_string()]);

    for (of_own, of_bound) in [(None, held), (held, None), (another, held), (held, another)] {
        w.profiles.set(vec![named(own, held), named(bound, held)]);
        let run = w.run(input.clone()).await;
        let (ok, sentence, card) = w
            .step(run, &json!({}), || {
                w.profiles
                    .set(vec![named(own, of_own), named(bound, of_bound)])
            })
            .await;
        assert!(card.is_some(), "the step did not ask: {sentence}");
        assert!(!ok, "{of_own:?}, {of_bound:?}: the step succeeded");
        assert_eq!(w.sent(), vec![], "{of_own:?}, {of_bound:?}");
    }
}

/// The run's tree server is called with the run's own token, so a change of
/// the profile's connections is nothing to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_step_on_the_tree_server_needs_no_connection_of_the_profile() {
    let mut w = World::new().await;
    w.h.service = w.h.service.with_run_tree_server(GITHUB);
    let profile = uuid::Uuid::new_v4();
    let named = |connection: Option<CredentialBindingId>| Named {
        id: profile,
        connection,
        tools: vec!["github.*"],
    };
    w.profiles.set(vec![named(Some(w.chosen))]);
    let mut input = w.choosing();
    input["profile"] = json!(profile.to_string());
    let run = w.run(input).await;
    w.give_token(run).await;

    let (ok, sentence, _) = w
        .step(run, &json!({}), || w.profiles.set(vec![named(None)]))
        .await;

    assert!(ok, "{sentence}");
    assert_eq!(
        w.sent(),
        vec![("push_files".to_string(), RUN_TOKEN.to_string(), json!({}))]
    );
}

/// A step is part of its run: once the run has ended, however it did, an
/// answer to its card calls nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_after_the_run_has_ended_calls_nothing() {
    let w = World::new().await;
    let run = w.run(w.choosing()).await;
    let (ok, sentence, card) = w.step(run, &json!({}), || {}).await;
    assert!(ok, "{sentence}");
    let card = card.expect("the step asks");
    let sent = w.sent().len();

    for ended in [
        ExecutionStatus::Cancelled,
        ExecutionStatus::Failed,
        ExecutionStatus::Completed,
    ] {
        w.set_status(card.execution_id, ended.clone()).await;
        let answer = w.h.service.run_approved_call(&card).await;
        assert!(answer.is_err(), "{ended:?}: the call ran: {answer:?}");
        assert_eq!(w.sent().len(), sent, "{ended:?}: the call was sent");
    }

    w.set_status(card.execution_id, ExecutionStatus::Running)
        .await;
    let answer = w.h.service.run_approved_call(&card).await;
    assert!(answer.is_ok(), "the run goes on: {answer:?}");
    assert_eq!(w.sent().len(), sent + 1);
}

/// A step's card made before cards said so is answered in one way, whether
/// its run is there, is gone or is another person's: nothing is sent, and the
/// sentence says to run the step again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steps_card_without_the_word_is_never_sent() {
    let w = World::new().await;
    let run = w.run(w.choosing()).await;
    let (ok, sentence, card) = w.step(run, &json!({}), || {}).await;
    assert!(ok, "{sentence}");
    let mut unmarked = card.expect("the step asks");
    unmarked.security_context_name = PLATFORM_CONTEXT.to_string();
    let sent = w.sent().len();

    let mut of_no_run = unmarked.clone();
    of_no_run.execution_id = ExecutionId::new();
    let mut anothers = unmarked.clone();
    anothers.user_sub = "user-2".to_string();
    for (which, card) in [
        ("of the run", unmarked),
        ("of no run", of_no_run),
        ("of another person", anothers),
    ] {
        let answer = w.h.service.run_approved_call(&card).await;
        assert!(
            matches!(&answer, Err(sentence) if sentence.contains("run the step again")),
            "a card {which}: {answer:?}"
        );
        assert_eq!(w.sent().len(), sent, "a card {which} was sent");
    }
}

/// The text of a step's card is of the tool's own arguments, as the card of
/// an agent's call is: those the tool declares, else all of them. The
/// version stored with it is read from those arguments too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steps_card_says_the_arguments_of_its_tool() {
    let mut w = World::new().await;
    let args = json!({ "repo": "web", "branch": "main" });
    for (declared, expected) in [
        (
            Some(vec!["repo".to_string()]),
            format!("{PUSH_FILES}\nrepo: web"),
        ),
        (None, format!("{PUSH_FILES} with arguments {args}")),
    ] {
        w.h.service.tool_router = Arc::new(
            ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(&[
                crate::domain::node_config::ToolCapabilityConfig {
                    tool_pattern: format!("{GITHUB}.*"),
                    requires_approval: true,
                    binding_argument: None,
                    approval_summary: declared,
                    version_argument: Some("branch".to_string()),
                },
            ]),
        );
        let run = w.run(w.choosing()).await;
        let (ok, sentence, card) = w.step(run, &args, || {}).await;
        assert!(ok, "{sentence}");
        let card = card.expect("the step asks");
        assert_eq!(card.summary, expected);
        assert_eq!(
            card.precondition,
            Some(json!({ "argument": "branch", "value": "main" }))
        );
        assert_eq!(
            card.arguments,
            json!({ "tool": PUSH_FILES, "args": args }),
            "the stored call is the step's"
        );
    }
}

/// A store whose runs cannot be read.
struct UnreadRuns;

fn unread<T>() -> Result<T, RepositoryError> {
    Err(RepositoryError::Database("no answer".to_string()))
}

#[async_trait]
impl WorkflowExecutionRepository for UnreadRuns {
    async fn save_for_tenant(
        &self,
        _: &TenantId,
        _: &WorkflowExecution,
    ) -> Result<(), RepositoryError> {
        unread()
    }
    async fn find_by_id_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Option<WorkflowExecution>, RepositoryError> {
        unread()
    }
    async fn find_active_for_tenant(
        &self,
        _: &TenantId,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unread()
    }
    async fn find_by_workflow_for_tenant(
        &self,
        _: &TenantId,
        _: crate::domain::workflow::WorkflowId,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unread()
    }
    async fn list_paginated_for_tenant(
        &self,
        _: &TenantId,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unread()
    }
    async fn list_paginated_all(
        &self,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unread()
    }
    async fn count_by_workflow_for_tenant(
        &self,
        _: &TenantId,
        _: crate::domain::workflow::WorkflowId,
    ) -> Result<i64, RepositoryError> {
        unread()
    }
    async fn add_running_state(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &StateName,
    ) -> Result<(), RepositoryError> {
        unread()
    }
    async fn remove_running_state(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &StateName,
    ) -> Result<(), RepositoryError> {
        unread()
    }
    async fn update_temporal_linkage_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &str,
        _: &str,
    ) -> Result<(), RepositoryError> {
        unread()
    }
    async fn append_event(
        &self,
        _: ExecutionId,
        _: i64,
        _: String,
        _: Value,
        _: Option<u8>,
    ) -> Result<(), RepositoryError> {
        unread()
    }
    async fn find_events_by_execution(
        &self,
        _: ExecutionId,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
        unread()
    }
    async fn find_tenant_id_by_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        unread()
    }
}

/// "No connection" is said only of a run that was read and chose none. Of a
/// run that is gone or cannot be read the card names nothing, and an answer
/// to it calls nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_says_no_connection_only_of_a_run_that_was_read() {
    let mut w = World::new().await;
    let run = w.run(json!({})).await;
    let (_, _, card) = w.step(run, &json!({}), || {}).await;
    let card = card.expect("the step asks");
    assert_eq!(w.h.service.connections_of(&card).await, Some(vec![]));

    let mut of_no_run = card.clone();
    of_no_run.execution_id = ExecutionId::new();
    assert_eq!(w.h.service.connections_of(&of_no_run).await, None);

    w.h.service =
        w.h.service
            .with_workflow_execution_repo(Arc::new(UnreadRuns));
    assert_eq!(w.h.service.connections_of(&card).await, None);
    let answer = w.h.service.run_approved_call(&card).await;
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!(w.sent(), vec![]);
}

/// The card says by the platform's own word that it is a step's. A card
/// without it, or one that has it and an agent, is no step's and sends
/// nothing under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_card_the_platform_stored_as_a_steps_is_run_as_one() {
    let w = World::new().await;
    let run = w.run(w.choosing()).await;
    let (ok, sentence, card) = w.step(run, &json!({}), || {}).await;
    assert!(ok, "{sentence}");
    let card = card.expect("the step asks");
    assert_eq!(card.security_context_name, STEP_CONTEXT);
    let sent = w.sent().len();

    let mut unmarked = card.clone();
    unmarked.security_context_name = PLATFORM_CONTEXT.to_string();
    let mut an_agents = card.clone();
    an_agents.agent_id = w.h.agent_id;
    let mut of_no_run = card;
    of_no_run.execution_id = ExecutionId::new();
    for (which, card) in [
        ("without the word", unmarked),
        ("of an agent", an_agents),
        ("of no run", of_no_run),
    ] {
        let answer = w.h.service.run_approved_call(&card).await;
        assert!(answer.is_err(), "a card {which} ran: {answer:?}");
        assert_eq!(w.sent().len(), sent, "a card {which} was sent");
    }
}

/// An agent of a workflow calls the same tool: its card is stored under the
/// agent's own context, and its call goes out as the agent made it, with the
/// connection its execution chose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_call_inside_a_workflow_is_not_a_step() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let chosen = github_bindings(&vault, &tenant).await;
    let approvals = approval_store();
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(&[
        crate::domain::node_config::ToolCapabilityConfig {
            tool_pattern: format!("{GITHUB}.*"),
            requires_approval: true,
            binding_argument: None,
            version_argument: None,
            approval_summary: None,
        },
    ]);
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![GITHUB.to_string()],
        router,
        workflow_id: Some(uuid::Uuid::new_v4()),
        approvals: Some(approvals.0.clone()),
        contexts: Some(json!({ GITHUB: chosen.0.to_string() })),
        ..Setup::gateway(&url)
    })
    .await;
    let token = h.session_for(h.agent_id, h.execution, &["*"]).await;
    let answer = h.route_with_meta(&token, PUSH_FILES, None).await.unwrap();
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(row.security_context_name, CONTEXT);

    let decided = approve_once(&h, &approvals, &row).await;

    assert_eq!(decided.error, None);
    assert_eq!(credentials_received(&stub), vec![GITHUB_CHOSEN.to_string()]);
    let received = stub.received.lock().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&received.tools[0].arguments_json).unwrap(),
        row.arguments
    );
}
