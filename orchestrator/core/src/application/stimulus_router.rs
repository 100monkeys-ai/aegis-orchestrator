// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The stimulus router's deterministic route (ADR-021, `POST /v1/stimuli`)
//!
//! A caller names the workflow a stimulus starts, by name and optionally
//! version, in the tenant the caller's token is in. The run acts as the
//! token's person: the body names no person, and nothing in it can.
//!
//! The contract, agreed with Carbon Forge (its ADR-0216 D2, 2026-12-16):
//!
//! - The body is `{source, idempotency_key, route: {workflow:
//!   "<name>[@<version>]"}, content: {event, input, trees, proposed}}`.
//! - A key is accepted once per (tenant, source, key) for 24 hours. A repeat
//!   answers 200 with the first answer and starts nothing.
//! - An accepted stimulus answers 202 `{stimulus_id, workflow_execution_id,
//!   html_url}`. A refused one answers 4xx or 5xx `{error, reason,
//!   retryable}`, [`retryable`] saying whether the same call can succeed
//!   later; the 409 `in_flight` of a key whose run is still starting names
//!   that run too, `{workflow_execution_id, html_url}`. A start that failed
//!   answers a code by its cause ([`start_failure_code`]).
//! - `proposed: true` starts the run marked proposed (Carbon Forge ADR-0217
//!   D2.4): core holds it to a proposal's restrictions, no vault, no
//!   environment and a read-only token (`domain::proposed_run`).
//!
//! The workflow's input is the content without `proposed`: `{event, input,
//! trees}`, with `carbon_pipeline.proposed: true` when it is proposed.
//!
//! An inline spec (AEGIS ADR-173): `route` is exactly one of `{workflow}`
//! or `{spec, name}`. `spec` is a manifest's text and `name` is `<tree
//! path>/<pipeline>@<sha256>`. The spec's bytes are registered as the
//! ephemeral version `<name>@<sha256>` for the token's person, once (D1 to
//! D4), and that version is started. Either shape's 202 names the version
//! it started as `workflow`, and so does every repeat of its key (D7).

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::application::start_workflow_execution::{
    StartWorkflowExecutionRequest, StartWorkflowExecutionUseCase,
};
use crate::domain::iam::UserIdentity;
use crate::domain::shared_kernel::{ExecutionId, StimulusId, TenantId};

/// How long a key holds its first answer.
pub const RECEIPT_TTL_HOURS: i64 = 24;

/// How long a starting call's hold on its key lasts without a renewal, and
/// how often the call renews it (ADR-173, Update of 2026-12-23, V1).
pub const LEASE_SECONDS: i64 = 60;
const LEASE_RENEWAL: std::time::Duration = std::time::Duration::from_secs(20);

/// The longest idempotency key accepted.
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// `POST /v1/stimuli`'s body.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StimulusRequest {
    pub source: String,
    pub idempotency_key: String,
    pub route: StimulusRoute,
    #[serde(default)]
    pub content: StimulusContent,
}

/// The longest inline spec accepted, in bytes (ADR-173 D1).
pub const MAX_SPEC_BYTES: usize = 256 * 1024;

/// Where the stimulus goes: a registered workflow, `{workflow:
/// "<name>[@<version>]"}`, or an inline spec, `{spec, name}` (ADR-173 D1).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StimulusRoute {
    #[serde(default)]
    pub workflow: Option<String>,
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// A route of one of the two shapes ADR-173 D1 admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route<'a> {
    /// A registered workflow, by name and optionally version.
    Named {
        name: &'a str,
        version: Option<&'a str>,
    },
    /// An inline spec, under `<name>@<sha256>`.
    Inline {
        spec: &'a str,
        name: &'a str,
        version: &'a str,
    },
}

/// The ephemeral version an inline spec was registered as, or already was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EphemeralVersion {
    /// The version's id: the run starts it by id, the only read that sees it.
    pub workflow_id: String,
    pub name: String,
    pub version: String,
}

/// Why an inline spec was not registered (ADR-173 D2, D3, D5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EphemeralRefusal {
    /// The spec failed the parser or a registration check: its sentence,
    /// verbatim.
    Invalid(String),
    /// The version is registered already, with other bytes.
    Conflict { name: String, version: String },
    /// A registered workflow holds the name.
    NameTaken { name: String },
    /// The engine's worker read the definition and refused it: sent again,
    /// it is refused again (zaru ITEM-1342).
    Rejected(String),
    /// The registry could not be reached or written.
    Unavailable(String),
}

impl EphemeralRefusal {
    /// The refusal of a registration that failed at the engine's worker: its
    /// verdict on the definition, or a worker that could not be given it.
    pub fn from_worker(error: anyhow::Error) -> Self {
        let sentence = format!("{error:#}");
        match error.downcast_ref::<crate::application::ports::WorkflowDefinitionRefused>() {
            Some(_) => Self::Rejected(sentence),
            None => Self::Unavailable(sentence),
        }
    }

    /// The refusal's code and sentence, as every surface answers them.
    pub fn code_and_sentence(&self) -> (&'static str, String) {
        let refusal = self.clone().into_refusal();
        (refusal.error, refusal.reason)
    }

    fn into_refusal(self) -> StimulusRefusal {
        match self {
            Self::Invalid(sentence) => StimulusRefusal::new(422, "invalid_spec", sentence),
            Self::Conflict { name, version } => StimulusRefusal::new(
                409,
                "ephemeral_version_conflict",
                format!(
                    "The workflow version '{name}@{version}' is already registered with other bytes; an ephemeral version never changes."
                ),
            ),
            Self::NameTaken { name } => StimulusRefusal::new(
                409,
                "name_taken",
                format!(
                    "The name '{name}' belongs to a registered workflow; an inline spec cannot run under it."
                ),
            ),
            Self::Rejected(e) => StimulusRefusal::new(
                422,
                "definition_rejected",
                format!(
                    "The stimulus was not accepted: the workflow engine refused its workflow's definition: {e}"
                ),
            ),
            Self::Unavailable(e) => {
                tracing::warn!(error = %e, "an inline spec could not be registered");
                StimulusRefusal::new(
                    503,
                    "registry_unavailable",
                    format!(
                        "The stimulus was not accepted: its workflow version could not be registered: {e}"
                    ),
                )
            }
        }
    }
}

/// Registers an inline spec's bytes as an ephemeral workflow version, once
/// (ADR-173 D2 to D5).
#[async_trait]
pub trait EphemeralWorkflowVersions: Send + Sync {
    /// Registers `spec` as `<name>@<version>` in `tenant`, for `person`;
    /// the same bytes again answer the version already registered.
    async fn register_ephemeral(
        &self,
        tenant: &TenantId,
        person: &UserIdentity,
        spec: &str,
        name: &str,
        version: &str,
    ) -> Result<EphemeralVersion, EphemeralRefusal>;
}

/// What the stimulus carries into the run.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StimulusContent {
    #[serde(default)]
    pub event: Value,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub trees: Value,
    #[serde(default)]
    pub proposed: bool,
}

/// The answer to an accepted stimulus, and to every repeat of its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StimulusReceipt {
    pub stimulus_id: StimulusId,
    pub workflow_execution_id: String,
    /// The version the run started, `<name>@<version>` (ADR-173 D7);
    /// absent only on a repeat of a key completed before it was recorded.
    pub workflow: Option<String>,
    pub html_url: Option<String>,
}

/// What the router answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StimulusAnswer {
    /// 202: the stimulus started its workflow.
    Accepted(StimulusReceipt),
    /// 200: the key was accepted before; nothing new was started.
    Repeated(StimulusReceipt),
}

/// A run that is still starting, and its page where Zaru's web origin is
/// known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StartingRun {
    pub workflow_execution_id: String,
    pub html_url: Option<String>,
}

/// A refused stimulus: its status and `{error, reason}`, and with
/// `in_flight` the run its key is starting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StimulusRefusal {
    pub status: u16,
    pub error: &'static str,
    pub reason: String,
    pub run: Option<StartingRun>,
}

impl StimulusRefusal {
    fn new(status: u16, error: &'static str, reason: impl Into<String>) -> Self {
        Self {
            status,
            error,
            reason: reason.into(),
            run: None,
        }
    }

    /// Whether the same stimulus, sent again, can be accepted.
    pub fn retryable(&self) -> bool {
        retryable(self.error)
    }
}

/// Whether a start refused with `code` can succeed when the same call is
/// sent again with nothing changed (ADR-173, Update of 2026-12-23, X1 and
/// X2). Such a call started nothing and let its key go, `in_flight` excepted,
/// which holds it. Any other code answers false, one not yet judged
/// included: its caller then shows the refusal at once and does not wait on
/// something that may never pass.
pub fn retryable(code: &str) -> bool {
    matches!(
        code,
        "in_flight"
            | "receipts_unavailable"
            | "registry_unavailable"
            | "rate_limited"
            | "engine_unavailable"
            | "repository_unavailable"
    )
}

/// The code of a start that failed with `e` (X2). `known_not_started` says
/// that the engine was asked and does not hold the run: an engine that did
/// not answer a start may have taken it, so without that the start is not
/// said to be one that can be sent again.
pub fn start_failure_code(e: &anyhow::Error, known_not_started: bool) -> &'static str {
    use crate::application::ports::WorkflowEngineUnavailable;
    use crate::domain::rate_limit::RateLimitExceeded;
    use crate::domain::run_tree::TreeHostUnavailable;
    if e.downcast_ref::<RateLimitExceeded>().is_some() {
        return "rate_limited";
    }
    if e.downcast_ref::<TreeHostUnavailable>().is_some() {
        return "repository_unavailable";
    }
    match e.downcast_ref::<WorkflowEngineUnavailable>() {
        Some(engine) if known_not_started || !engine.may_have_started => "engine_unavailable",
        _ => "workflow_not_started",
    }
}

/// The key a receipt is held under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReceiptKey {
    pub tenant_id: TenantId,
    pub source: String,
    pub idempotency_key: String,
}

/// Who holds a key while its run starts: the call, and the execution its
/// run will be, saved with the key before anything starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder {
    pub stimulus_id: StimulusId,
    pub execution_id: ExecutionId,
}

impl Holder {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            stimulus_id: StimulusId::new(),
            execution_id: ExecutionId::new(),
        }
    }
}

/// What reserving a key found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// The key is now held for this stimulus.
    Fresh,
    /// The key was held, within its 24 hours, by an earlier stimulus; the
    /// execution and the version it started are absent while that stimulus
    /// is still starting.
    Held {
        stimulus_id: StimulusId,
        workflow_execution_id: Option<String>,
        workflow: Option<String>,
        /// The execution its run will be, while it is still starting. `None`
        /// too for a receipt that has no lease.
        starting: Option<ExecutionId>,
    },
    /// The key's holder stopped renewing its lease before it named a run.
    /// `launched` is the version it had handed to the engine, if it had.
    Lapsed {
        holder: Holder,
        launched: Option<String>,
    },
}

/// The receipts the router keeps, one per (tenant, source, key), each held
/// for [`RECEIPT_TTL_HOURS`]. Every write names the stimulus it is made for
/// and changes nothing once another stimulus holds the key.
#[async_trait]
pub trait StimulusReceipts: Send + Sync {
    /// Holds `key` for `holder`, unless an unexpired receipt holds it.
    async fn reserve(&self, key: &ReceiptKey, holder: Holder) -> anyhow::Result<Reservation>;
    /// Extends the lease on `key`; false when `stimulus_id` no longer holds
    /// it.
    async fn renew(&self, key: &ReceiptKey, stimulus_id: StimulusId) -> anyhow::Result<bool>;
    /// Marks `key`'s run, a version `<name>@<version>`, as about to be
    /// handed to the engine; false when `stimulus_id` no longer holds it.
    async fn launching(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        workflow: &str,
    ) -> anyhow::Result<bool>;
    /// Gives `key` to `holder` if `lapsed` still holds it with a lapsed
    /// lease, launched or not as it was read; false when it does not.
    async fn take_over(
        &self,
        key: &ReceiptKey,
        lapsed: Holder,
        launched: bool,
        holder: Holder,
    ) -> anyhow::Result<bool>;
    /// Records the execution the stimulus holding `key` started, and the
    /// workflow version it started, `<name>@<version>`; false when
    /// `stimulus_id` no longer holds it unanswered.
    async fn complete(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        workflow_execution_id: &str,
        workflow: &str,
    ) -> anyhow::Result<bool>;
    /// Lets `key` go: the stimulus holding it started nothing.
    async fn release(&self, key: &ReceiptKey, stimulus_id: StimulusId) -> anyhow::Result<()>;
}

/// What claiming a key answers.
pub enum Claim {
    /// The key is this call's: it starts the run.
    Held(StartHold),
    /// The key's run, already started.
    Answered {
        stimulus_id: StimulusId,
        execution: String,
        workflow: Option<String>,
    },
    /// Another call is still starting the key's run, this one where it is
    /// known.
    InFlight(Option<ExecutionId>),
}

/// Claims `key` for a new start (ADR-173, Update of 2026-12-23, V3). A key
/// whose holder's lease lapsed is not free by that alone: when its run had
/// been handed to the engine, the engine is asked whether it holds the run.
/// If it does, the key answers that run; if it cannot say, the key stays
/// held; only a run that never started frees its key.
pub async fn claim(
    receipts: &Arc<dyn StimulusReceipts>,
    workflows: Option<&dyn StartWorkflowExecutionUseCase>,
    key: ReceiptKey,
) -> anyhow::Result<Claim> {
    let holder = Holder::new();
    let held = |key: ReceiptKey| {
        Claim::Held(StartHold {
            receipts: receipts.clone(),
            key,
            holder,
            called: std::sync::OnceLock::new(),
            launched: std::sync::OnceLock::new(),
        })
    };
    let (lapsed, launched) = match receipts.reserve(&key, holder).await? {
        Reservation::Fresh => return Ok(held(key)),
        Reservation::Held {
            stimulus_id,
            workflow_execution_id: Some(execution),
            workflow,
            ..
        } => {
            return Ok(Claim::Answered {
                stimulus_id,
                execution,
                workflow,
            })
        }
        Reservation::Held { starting, .. } => return Ok(Claim::InFlight(starting)),
        Reservation::Lapsed { holder, launched } => (holder, launched),
    };
    if let Some(workflow) = &launched {
        match has_started(workflows, &key.tenant_id, lapsed.execution_id).await {
            Ok(true) => {
                let execution = lapsed.execution_id.0.to_string();
                receipts
                    .complete(&key, lapsed.stimulus_id, &execution, workflow)
                    .await?;
                return Ok(Claim::Answered {
                    stimulus_id: lapsed.stimulus_id,
                    execution,
                    workflow: launched,
                });
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, execution = %lapsed.execution_id.0,
                    "a lapsed key stays held: the engine could not say whether its run started");
                return Ok(Claim::InFlight(Some(lapsed.execution_id)));
            }
        }
    }
    if receipts
        .take_over(&key, lapsed, launched.is_some(), holder)
        .await?
    {
        tracing::info!(execution = %lapsed.execution_id.0,
            "took over a key whose holder died before its run started");
        Ok(held(key))
    } else {
        // Another call took it over first; the next call is told its run.
        Ok(Claim::InFlight(None))
    }
}

async fn has_started(
    workflows: Option<&dyn StartWorkflowExecutionUseCase>,
    tenant: &TenantId,
    execution: ExecutionId,
) -> anyhow::Result<bool> {
    match workflows {
        Some(workflows) => workflows.started_run(tenant, execution).await,
        None => anyhow::bail!("this node starts no workflow"),
    }
}

/// What became of a start that failed under a key (V4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedStart {
    /// Its run is there all the same, and its key answers it.
    Started { execution: String, workflow: String },
    /// Nothing started, and its key is let go.
    NotStarted,
    /// The engine cannot say whether it holds this run: its key stays held.
    Unknown(ExecutionId),
}

/// A key held for one start: its lease, renewed while the start works, and
/// the fence its run passes on its way to the engine.
pub struct StartHold {
    receipts: Arc<dyn StimulusReceipts>,
    key: ReceiptKey,
    holder: Holder,
    /// The version the key answers, where the call names it itself.
    called: std::sync::OnceLock<String>,
    /// The version handed to the engine, once it is.
    launched: std::sync::OnceLock<String>,
}

impl StartHold {
    /// The stimulus holding the key.
    pub fn stimulus_id(&self) -> StimulusId {
        self.holder.stimulus_id
    }

    /// The execution the run is started as.
    pub fn execution_id(&self) -> ExecutionId {
        self.holder.execution_id
    }

    /// The key answers its run as `workflow`, whatever version the start
    /// resolves: an ephemeral version is named by its route.
    pub fn call(&self, workflow: &str) {
        // Set once: a start runs one version.
        let _ = self.called.set(workflow.to_string());
    }

    fn named<'a>(&'a self, workflow: &'a str) -> &'a str {
        self.called.get().map_or(workflow, String::as_str)
    }

    /// Passes the run to the engine: called once, straight before the call
    /// that starts it. An error means the key is another call's now, or
    /// could not be checked, and nothing may be started.
    pub async fn launch(&self, workflow: &str) -> anyhow::Result<()> {
        let workflow = self.named(workflow);
        if !self
            .receipts
            .launching(&self.key, self.holder.stimulus_id, workflow)
            .await?
        {
            anyhow::bail!(TAKEN_OVER);
        }
        // Set once: a start launches one run.
        let _ = self.launched.set(workflow.to_string());
        Ok(())
    }

    /// The run is on record and will start on its own, after this call has
    /// ended: its key answers it from now on. An error means the key is
    /// another call's now, or could not be written, and nothing may be
    /// started.
    pub async fn answer(&self, workflow: &str) -> anyhow::Result<()> {
        let execution = self.holder.execution_id.0.to_string();
        let answered = self
            .receipts
            .complete(
                &self.key,
                self.holder.stimulus_id,
                &execution,
                self.named(workflow),
            )
            .await?;
        anyhow::ensure!(answered, TAKEN_OVER);
        Ok(())
    }

    /// Runs `work`, renewing the key's lease until it ends.
    pub async fn renewing<F: std::future::Future>(&self, work: F) -> F::Output {
        tokio::select! {
            output = work => output,
            never = self.renew_until_dropped() => match never {},
        }
    }

    async fn renew_until_dropped(&self) -> std::convert::Infallible {
        loop {
            tokio::time::sleep(LEASE_RENEWAL).await;
            match self
                .receipts
                .renew(&self.key, self.holder.stimulus_id)
                .await
            {
                Ok(true) => {}
                Ok(false) => tracing::debug!(execution = %self.holder.execution_id.0,
                    "a start's key is answered already, or another call's; its lease is not renewed"),
                Err(e) => tracing::warn!(error = %e, execution = %self.holder.execution_id.0,
                    "a start's lease on its key was not renewed"),
            }
        }
    }

    /// The start ended having started `execution`, a run of `workflow`: its
    /// key answers it from now on.
    pub async fn complete(&self, execution: &str, workflow: &str) {
        // False when the key answers the run already.
        if let Err(e) = self
            .receipts
            .complete(&self.key, self.holder.stimulus_id, execution, workflow)
            .await
        {
            tracing::warn!(error = %e, execution,
                "a run started but its key's receipt was not completed");
        }
    }

    /// The start failed. Lets the key go if nothing started, and answers
    /// the run if it had reached the engine and is there (V4). While the
    /// engine cannot say, the key stays held until its lease lapses and a
    /// later call asks again.
    pub async fn fail(&self, workflows: Option<&dyn StartWorkflowExecutionUseCase>) -> FailedStart {
        if let Some(workflow) = self.launched.get() {
            let execution = self.holder.execution_id;
            match has_started(workflows, &self.key.tenant_id, execution).await {
                Ok(true) => {
                    let execution = execution.0.to_string();
                    self.complete(&execution, workflow).await;
                    return FailedStart::Started {
                        execution,
                        workflow: workflow.clone(),
                    };
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, execution = %execution.0,
                        "a failed start keeps its key: the engine could not say whether its run started");
                    return FailedStart::Unknown(execution);
                }
            }
        }
        if let Err(e) = self
            .receipts
            .release(&self.key, self.holder.stimulus_id)
            .await
        {
            tracing::warn!(error = %e, "could not let a stimulus key go");
        }
        FailedStart::NotStarted
    }
}

const TAKEN_OVER: &str = "its idempotency key was taken over by a later call while it was starting";

/// Runs `work` to its end though its caller stops waiting for it.
///
/// A server drops a request's future when its client disconnects. A run's
/// start dropped that way neither completes nor releases its idempotency
/// key, so every retry is answered `in_flight` until its lease lapses, and
/// then starts all over (zaru ITEM-1781). On a task of its own the start
/// finishes, and its key answers the run or is let go (ADR-173 U3).
pub async fn to_its_end<F>(work: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    use tracing::Instrument;
    match tokio::spawn(work.instrument(tracing::Span::current())).await {
        Ok(output) => output,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // Only a runtime shutting down cancels the task, and it drops
            // this future too.
            Err(_) => std::future::pending().await,
        },
    }
}

/// The router: validates a stimulus, accepts its key once, and starts the
/// named workflow as the token's person in the token's tenant.
#[derive(Clone)]
pub struct StimulusRouter {
    receipts: Arc<dyn StimulusReceipts>,
    workflows: Arc<dyn StartWorkflowExecutionUseCase>,
    ephemeral: Arc<dyn EphemeralWorkflowVersions>,
    /// Zaru's web origin, for a run's page; absent where none is configured.
    web_origin: Option<String>,
}

impl StimulusRouter {
    pub fn new(
        receipts: Arc<dyn StimulusReceipts>,
        workflows: Arc<dyn StartWorkflowExecutionUseCase>,
        ephemeral: Arc<dyn EphemeralWorkflowVersions>,
        web_origin: Option<String>,
    ) -> Self {
        Self {
            receipts,
            workflows,
            ephemeral,
            web_origin,
        }
    }

    /// Routes one stimulus for `person` in `tenant`, to its end though the
    /// caller hangs up ([`to_its_end`]).
    pub async fn route(
        &self,
        tenant: &TenantId,
        person: &UserIdentity,
        request: StimulusRequest,
    ) -> Result<StimulusAnswer, StimulusRefusal> {
        let (router, tenant, person) = (self.clone(), tenant.clone(), person.clone());
        to_its_end(async move { router.route_once(&tenant, &person, request).await }).await
    }

    async fn route_once(
        &self,
        tenant: &TenantId,
        person: &UserIdentity,
        request: StimulusRequest,
    ) -> Result<StimulusAnswer, StimulusRefusal> {
        let route = validate(&request)?;
        let key = ReceiptKey {
            tenant_id: tenant.clone(),
            source: request.source.clone(),
            idempotency_key: request.idempotency_key.clone(),
        };
        let workflows = Some(self.workflows.as_ref());
        let hold = match claim(&self.receipts, workflows, key)
            .await
            .map_err(unavailable)?
        {
            Claim::Held(hold) => hold,
            Claim::Answered {
                stimulus_id,
                execution,
                workflow,
            } => {
                return Ok(StimulusAnswer::Repeated(self.receipt(
                    stimulus_id,
                    execution,
                    workflow,
                )));
            }
            Claim::InFlight(run) => return Err(self.in_flight(run)),
        };
        let mut input = serde_json::json!({
            "event": request.content.event,
            "input": request.content.input,
            "trees": request.content.trees,
        });
        // Carbon Forge ADR-0217 D2.4: core holds a proposed run to a
        // proposal's restrictions.
        if request.content.proposed {
            crate::domain::proposed_run::mark_proposed(&mut input);
        }
        let (start, shown, inline) = match route {
            Route::Named { name, version } => (
                start_request(name, version, tenant, input),
                request.route.workflow.clone().unwrap_or_default(),
                None,
            ),
            Route::Inline {
                spec,
                name,
                version,
            } => {
                let registering = self
                    .ephemeral
                    .register_ephemeral(tenant, person, spec, name, version);
                let registered = match hold.renewing(registering).await {
                    Ok(registered) => registered,
                    Err(refusal) => {
                        hold.fail(workflows).await;
                        return Err(refusal.into_refusal());
                    }
                };
                let shown = format!("{}@{}", registered.name, registered.version);
                hold.call(&shown);
                (
                    start_request(&registered.workflow_id, None, tenant, input),
                    shown.clone(),
                    Some(shown),
                )
            }
        };
        let starting = self
            .workflows
            .start_held_for_tenant(tenant, start, Some(person), &hold);
        let started = match hold.renewing(starting).await {
            Ok(started) => started,
            Err(e) => {
                return match hold.fail(workflows).await {
                    FailedStart::Started {
                        execution,
                        workflow,
                    } => {
                        tracing::warn!(error = %e, execution, "a stimulus's start failed after its run started");
                        Ok(StimulusAnswer::Accepted(self.receipt(
                            hold.stimulus_id(),
                            execution,
                            Some(workflow),
                        )))
                    }
                    FailedStart::NotStarted => Err(StimulusRefusal::new(
                        422,
                        start_failure_code(&e, true),
                        format!("The workflow '{shown}' was not started: {e}"),
                    )),
                    FailedStart::Unknown(run) => {
                        tracing::warn!(error = %e, execution = %run.0, "a stimulus's start failed and its run may be there");
                        Err(self.in_flight(Some(run)))
                    }
                };
            }
        };
        // An ephemeral version is named by the route's name; a registered
        // one by the version the start resolved.
        let workflow = inline.unwrap_or(started.workflow);
        hold.complete(&started.execution_id, &workflow).await;
        Ok(StimulusAnswer::Accepted(self.receipt(
            hold.stimulus_id(),
            started.execution_id,
            Some(workflow),
        )))
    }

    /// The refusal of a call whose key is still starting `run`, or whose run
    /// the engine cannot yet speak for.
    fn in_flight(&self, run: Option<ExecutionId>) -> StimulusRefusal {
        let mut refusal = StimulusRefusal::new(
            409,
            "in_flight",
            "A stimulus with this idempotency key is still starting its run. Send it again in a moment.",
        );
        refusal.run = run.map(|run| {
            let run = run.0.to_string();
            StartingRun {
                html_url: self.page_of(&run),
                workflow_execution_id: run,
            }
        });
        refusal
    }

    /// The page of `run`, where Zaru's web origin is known.
    fn page_of(&self, run: &str) -> Option<String> {
        let origin = self.web_origin.as_deref()?;
        Some(run_page(origin, run))
    }

    fn receipt(
        &self,
        stimulus_id: StimulusId,
        workflow_execution_id: String,
        workflow: Option<String>,
    ) -> StimulusReceipt {
        let html_url = self.page_of(&workflow_execution_id);
        StimulusReceipt {
            stimulus_id,
            workflow_execution_id,
            workflow,
            html_url,
        }
    }
}

/// A source is lowercase letters, digits and `-`; a key is 1 to 128
/// characters; a route is one of ADR-173 D1's two shapes.
fn validate(request: &StimulusRequest) -> Result<Route<'_>, StimulusRefusal> {
    let invalid = |reason: &str| Err(StimulusRefusal::new(400, "invalid_stimulus", reason));
    let source = &request.source;
    if source.is_empty()
        || source.len() > 64
        || !source
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return invalid("`source` must be 1 to 64 lowercase letters, digits and '-'.");
    }
    let key = &request.idempotency_key;
    if key.is_empty() || key.chars().count() > MAX_IDEMPOTENCY_KEY_LEN {
        return invalid("`idempotency_key` must be 1 to 128 characters.");
    }
    let route = &request.route;
    match (&route.workflow, &route.spec, &route.name) {
        (Some(workflow), None, None) => {
            let (name, version) = match workflow.split_once('@') {
                Some((name, version)) => (name, Some(version)),
                None => (workflow.as_str(), None),
            };
            if name.trim().is_empty() || version.is_some_and(|v| v.trim().is_empty()) {
                return invalid(
                    "`route.workflow` must name a workflow: `<name>` or `<name>@<version>`.",
                );
            }
            Ok(Route::Named { name, version })
        }
        (None, Some(spec), Some(full)) => {
            let (name, version) = inline_spec(spec, full)
                .map_err(|reason| StimulusRefusal::new(400, "invalid_stimulus", reason))?;
            Ok(Route::Inline {
                spec,
                name,
                version,
            })
        }
        _ => invalid("`route` must be exactly one of `{workflow}` or `{spec, name}`."),
    }
}

/// An inline spec's `spec` and `name` as ADR-173 D1 admits them: a
/// manifest's text of 1 byte to 256 KiB, and `<tree path>/<pipeline>@<sha256>`
/// split on its last `@`. Answers the name and version, or the sentence
/// refusing them.
pub fn inline_spec<'a>(spec: &str, full: &'a str) -> Result<(&'a str, &'a str), &'static str> {
    if spec.is_empty() || spec.len() > MAX_SPEC_BYTES {
        return Err("`spec` must be a manifest's text, 1 byte to 256 KiB.");
    }
    let (name, version) = full.rsplit_once('@').unwrap_or((full, ""));
    if name.is_empty()
        || version.len() != 64
        || !version
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    {
        return Err(
            "`name` must be `<tree path>/<pipeline>@<sha256>`, the sha256 64 lowercase hex characters.",
        );
    }
    Ok((name, version))
}

/// The page of a run, on Zaru's web origin.
pub fn run_page(web_origin: &str, workflow_execution_id: &str) -> String {
    format!(
        "{}/dashboard/executions/{workflow_execution_id}?type=workflow",
        web_origin.trim_end_matches('/')
    )
}

fn unavailable(e: anyhow::Error) -> StimulusRefusal {
    tracing::warn!(error = %e, "the stimulus receipts could not be read");
    StimulusRefusal::new(
        503,
        "receipts_unavailable",
        "The stimulus was not accepted: its idempotency key could not be checked. Send it again.",
    )
}

/// A receipt held in memory: its holder, its run once started, the version
/// handed to the engine, when it was received and when its lease lapses.
struct HeldReceipt {
    holder: Holder,
    execution: Option<String>,
    workflow: Option<String>,
    received_at: chrono::DateTime<chrono::Utc>,
    lease_until: chrono::DateTime<chrono::Utc>,
}

impl HeldReceipt {
    fn new(holder: Holder) -> Self {
        let now = chrono::Utc::now();
        Self {
            holder,
            execution: None,
            workflow: None,
            received_at: now,
            lease_until: now + chrono::Duration::seconds(LEASE_SECONDS),
        }
    }

    fn renew(&mut self) {
        self.lease_until = chrono::Utc::now() + chrono::Duration::seconds(LEASE_SECONDS);
    }

    fn lapsed(&self) -> bool {
        self.execution.is_none() && self.lease_until <= chrono::Utc::now()
    }
}

/// Receipts held in memory, for a node with no database and for tests.
#[derive(Default)]
pub struct InMemoryStimulusReceipts {
    held: tokio::sync::Mutex<std::collections::HashMap<ReceiptKey, HeldReceipt>>,
}

impl InMemoryStimulusReceipts {
    /// Ages `key`'s receipt by `hours`, as if it were held that much earlier.
    pub async fn age(&self, key: &ReceiptKey, hours: i64) {
        if let Some(entry) = self.held.lock().await.get_mut(key) {
            entry.received_at -= chrono::Duration::hours(hours);
        }
    }

    /// Lapses `key`'s lease, as if its holder had died.
    pub async fn lapse(&self, key: &ReceiptKey) {
        if let Some(entry) = self.held.lock().await.get_mut(key) {
            entry.lease_until = chrono::Utc::now();
        }
    }

    /// Changes `key`'s receipt while `stimulus_id` holds it unanswered;
    /// false when it does not.
    async fn while_starting(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        change: impl FnOnce(&mut HeldReceipt) + Send,
    ) -> bool {
        match self.held.lock().await.get_mut(key) {
            Some(entry) if entry.holder.stimulus_id == stimulus_id && entry.execution.is_none() => {
                change(entry);
                true
            }
            _ => false,
        }
    }
}

#[async_trait]
impl StimulusReceipts for InMemoryStimulusReceipts {
    async fn reserve(&self, key: &ReceiptKey, holder: Holder) -> anyhow::Result<Reservation> {
        let mut held = self.held.lock().await;
        if let Some(entry) = held.get(key) {
            let age = chrono::Utc::now() - entry.received_at;
            if age < chrono::Duration::hours(RECEIPT_TTL_HOURS) {
                if entry.lapsed() {
                    return Ok(Reservation::Lapsed {
                        holder: entry.holder,
                        launched: entry.workflow.clone(),
                    });
                }
                let starts = entry.execution.is_none();
                return Ok(Reservation::Held {
                    stimulus_id: entry.holder.stimulus_id,
                    workflow_execution_id: entry.execution.clone(),
                    workflow: entry.workflow.clone(),
                    starting: starts.then_some(entry.holder.execution_id),
                });
            }
        }
        held.insert(key.clone(), HeldReceipt::new(holder));
        Ok(Reservation::Fresh)
    }

    async fn renew(&self, key: &ReceiptKey, stimulus_id: StimulusId) -> anyhow::Result<bool> {
        Ok(self
            .while_starting(key, stimulus_id, HeldReceipt::renew)
            .await)
    }

    async fn launching(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        workflow: &str,
    ) -> anyhow::Result<bool> {
        Ok(self
            .while_starting(key, stimulus_id, |entry| {
                entry.workflow = Some(workflow.to_string());
                entry.renew();
            })
            .await)
    }

    async fn take_over(
        &self,
        key: &ReceiptKey,
        lapsed: Holder,
        launched: bool,
        holder: Holder,
    ) -> anyhow::Result<bool> {
        match self.held.lock().await.get_mut(key) {
            Some(entry)
                if entry.holder == lapsed
                    && entry.lapsed()
                    && entry.workflow.is_some() == launched =>
            {
                *entry = HeldReceipt::new(holder);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn complete(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        workflow_execution_id: &str,
        workflow: &str,
    ) -> anyhow::Result<bool> {
        Ok(self
            .while_starting(key, stimulus_id, |entry| {
                entry.execution = Some(workflow_execution_id.to_string());
                entry.workflow = Some(workflow.to_string());
            })
            .await)
    }

    async fn release(&self, key: &ReceiptKey, stimulus_id: StimulusId) -> anyhow::Result<()> {
        let mut held = self.held.lock().await;
        if held.get(key).is_some_and(|entry| {
            entry.holder.stimulus_id == stimulus_id && entry.execution.is_none()
        }) {
            held.remove(key);
        }
        Ok(())
    }
}

fn start_request(
    name: &str,
    version: Option<&str>,
    tenant: &TenantId,
    input: Value,
) -> StartWorkflowExecutionRequest {
    StartWorkflowExecutionRequest {
        key_scopes: None,
        workflow_id: name.to_string(),
        input,
        blackboard: None,
        version: version.map(str::to_string),
        tenant_id: Some(tenant.clone()),
        security_context_name: None,
        intent: None,
        workload_initiator: None,
        seal_attestation: None,
    }
}

#[cfg(test)]
#[path = "stimulus_router_tests.rs"]
mod tests;
