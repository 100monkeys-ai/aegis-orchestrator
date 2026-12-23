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
//!   html_url}`. A refused one answers 4xx `{error, reason}`.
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
use crate::domain::shared_kernel::{StimulusId, TenantId};

/// How long a key holds its first answer.
pub const RECEIPT_TTL_HOURS: i64 = 24;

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

/// A refused stimulus: its status and `{error, reason}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StimulusRefusal {
    pub status: u16,
    pub error: &'static str,
    pub reason: String,
}

impl StimulusRefusal {
    fn new(status: u16, error: &'static str, reason: impl Into<String>) -> Self {
        Self {
            status,
            error,
            reason: reason.into(),
        }
    }
}

/// The key a receipt is held under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReceiptKey {
    pub tenant_id: TenantId,
    pub source: String,
    pub idempotency_key: String,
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
    },
}

/// The receipts the router keeps, one per (tenant, source, key), each held
/// for [`RECEIPT_TTL_HOURS`].
#[async_trait]
pub trait StimulusReceipts: Send + Sync {
    /// Holds `key` for `stimulus_id`, unless an unexpired receipt holds it.
    async fn reserve(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
    ) -> anyhow::Result<Reservation>;
    /// Records the execution the stimulus holding `key` started, and the
    /// workflow version it started, `<name>@<version>`.
    async fn complete(
        &self,
        key: &ReceiptKey,
        workflow_execution_id: &str,
        workflow: &str,
    ) -> anyhow::Result<()>;
    /// Lets `key` go: the stimulus holding it started nothing.
    async fn release(&self, key: &ReceiptKey) -> anyhow::Result<()>;
}

/// Runs `work` to its end though its caller stops waiting for it.
///
/// A server drops a request's future when its client disconnects. A run's
/// start dropped that way neither completes nor releases its idempotency
/// key, so every retry is answered `in_flight` until the receipt's
/// [`RECEIPT_TTL_HOURS`] pass (zaru ITEM-1781). On a task of its own the
/// start finishes, and its key answers the run or is let go (ADR-173 U3).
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
        let stimulus_id = StimulusId::new();
        match self
            .receipts
            .reserve(&key, stimulus_id)
            .await
            .map_err(unavailable)?
        {
            Reservation::Held {
                stimulus_id,
                workflow_execution_id: Some(execution),
                workflow,
            } => {
                return Ok(StimulusAnswer::Repeated(self.receipt(
                    stimulus_id,
                    execution,
                    workflow,
                )));
            }
            Reservation::Held { .. } => {
                return Err(StimulusRefusal::new(
                    409,
                    "in_flight",
                    "A stimulus with this idempotency key is still starting its run. Send it again in a moment.",
                ));
            }
            Reservation::Fresh => {}
        }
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
                let registered = match self
                    .ephemeral
                    .register_ephemeral(tenant, person, spec, name, version)
                    .await
                {
                    Ok(registered) => registered,
                    Err(refusal) => {
                        self.release(&key).await;
                        return Err(refusal.into_refusal());
                    }
                };
                let shown = format!("{}@{}", registered.name, registered.version);
                (
                    start_request(&registered.workflow_id, None, tenant, input),
                    shown.clone(),
                    Some(shown),
                )
            }
        };
        let started = match self
            .workflows
            .start_execution_for_tenant(tenant, start, Some(person))
            .await
        {
            Ok(started) => started,
            Err(e) => {
                self.release(&key).await;
                return Err(StimulusRefusal::new(
                    422,
                    "workflow_not_started",
                    format!("The workflow '{shown}' was not started: {e}"),
                ));
            }
        };
        // An ephemeral version is named by the route's name; a registered
        // one by the version the start resolved.
        let workflow = inline.unwrap_or(started.workflow);
        if let Err(e) = self
            .receipts
            .complete(&key, &started.execution_id, &workflow)
            .await
        {
            tracing::warn!(error = %e, execution = %started.execution_id,
                "a stimulus started its run but its receipt was not completed");
        }
        Ok(StimulusAnswer::Accepted(self.receipt(
            stimulus_id,
            started.execution_id,
            Some(workflow),
        )))
    }

    /// Lets `key` go: its stimulus started nothing.
    async fn release(&self, key: &ReceiptKey) {
        if let Err(released) = self.receipts.release(key).await {
            tracing::warn!(error = %released, "could not let a stimulus key go");
        }
    }

    fn receipt(
        &self,
        stimulus_id: StimulusId,
        workflow_execution_id: String,
        workflow: Option<String>,
    ) -> StimulusReceipt {
        let html_url = self
            .web_origin
            .as_deref()
            .map(|origin| run_page(origin, &workflow_execution_id));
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

/// A receipt held in memory: its stimulus, its run and the version it
/// started once started, and when it was received.
type HeldReceipt = (
    StimulusId,
    Option<String>,
    Option<String>,
    chrono::DateTime<chrono::Utc>,
);

/// Receipts held in memory, for a node with no database and for tests.
#[derive(Default)]
pub struct InMemoryStimulusReceipts {
    held: tokio::sync::Mutex<std::collections::HashMap<ReceiptKey, HeldReceipt>>,
}

impl InMemoryStimulusReceipts {
    /// Ages `key`'s receipt by `hours`, as if it were held that much earlier.
    pub async fn age(&self, key: &ReceiptKey, hours: i64) {
        if let Some(entry) = self.held.lock().await.get_mut(key) {
            entry.3 -= chrono::Duration::hours(hours);
        }
    }
}

#[async_trait]
impl StimulusReceipts for InMemoryStimulusReceipts {
    async fn reserve(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
    ) -> anyhow::Result<Reservation> {
        let mut held = self.held.lock().await;
        let now = chrono::Utc::now();
        if let Some((id, execution, workflow, at)) = held.get(key) {
            if now - *at < chrono::Duration::hours(RECEIPT_TTL_HOURS) {
                return Ok(Reservation::Held {
                    stimulus_id: *id,
                    workflow_execution_id: execution.clone(),
                    workflow: workflow.clone(),
                });
            }
        }
        held.insert(key.clone(), (stimulus_id, None, None, now));
        Ok(Reservation::Fresh)
    }

    async fn complete(
        &self,
        key: &ReceiptKey,
        workflow_execution_id: &str,
        workflow: &str,
    ) -> anyhow::Result<()> {
        if let Some(entry) = self.held.lock().await.get_mut(key) {
            entry.1 = Some(workflow_execution_id.to_string());
            entry.2 = Some(workflow.to_string());
        }
        Ok(())
    }

    async fn release(&self, key: &ReceiptKey) -> anyhow::Result<()> {
        self.held.lock().await.remove(key);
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
