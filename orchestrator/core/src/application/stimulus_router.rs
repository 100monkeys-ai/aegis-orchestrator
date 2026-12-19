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
//! - `proposed: true` is refused (422) until a proposal's restrictions are
//!   enforced: no vault, no environment, read-only tree access.
//!
//! The workflow's input is the content without `proposed`: `{event, input,
//! trees}`.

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

/// The refusal of a proposed run, verbatim as agreed.
pub const PROPOSED_RUN_REASON: &str = "This run was not started: it is a proposed change, and AEGIS does not yet run proposed changes under their restrictions (no vault, no environment, read-only tree access).";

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

/// Where the stimulus goes: a registered workflow, `<name>[@<version>]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StimulusRoute {
    pub workflow: String,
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
    /// execution is absent while that stimulus is still starting.
    Held {
        stimulus_id: StimulusId,
        workflow_execution_id: Option<String>,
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
    /// Records the execution the stimulus holding `key` started.
    async fn complete(&self, key: &ReceiptKey, workflow_execution_id: &str) -> anyhow::Result<()>;
    /// Lets `key` go: the stimulus holding it started nothing.
    async fn release(&self, key: &ReceiptKey) -> anyhow::Result<()>;
}

/// The router: validates a stimulus, accepts its key once, and starts the
/// named workflow as the token's person in the token's tenant.
pub struct StimulusRouter {
    receipts: Arc<dyn StimulusReceipts>,
    workflows: Arc<dyn StartWorkflowExecutionUseCase>,
    /// Zaru's web origin, for a run's page; absent where none is configured.
    web_origin: Option<String>,
}

impl StimulusRouter {
    pub fn new(
        receipts: Arc<dyn StimulusReceipts>,
        workflows: Arc<dyn StartWorkflowExecutionUseCase>,
        web_origin: Option<String>,
    ) -> Self {
        Self {
            receipts,
            workflows,
            web_origin,
        }
    }

    /// Routes one stimulus for `person` in `tenant`.
    pub async fn route(
        &self,
        tenant: &TenantId,
        person: &UserIdentity,
        request: StimulusRequest,
    ) -> Result<StimulusAnswer, StimulusRefusal> {
        validate(&request)?;
        if request.content.proposed {
            return Err(StimulusRefusal::new(
                422,
                "proposed_run_not_supported",
                PROPOSED_RUN_REASON,
            ));
        }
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
            } => {
                return Ok(StimulusAnswer::Repeated(
                    self.receipt(stimulus_id, execution),
                ));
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
        let (name, version) = request.workflow_and_version();
        let input = serde_json::json!({
            "event": request.content.event,
            "input": request.content.input,
            "trees": request.content.trees,
        });
        let started = match self
            .workflows
            .start_execution_for_tenant(
                tenant,
                start_request(name, version, tenant, input),
                Some(person),
            )
            .await
        {
            Ok(started) => started,
            Err(e) => {
                if let Err(released) = self.receipts.release(&key).await {
                    tracing::warn!(error = %released, "could not let a stimulus key go");
                }
                return Err(StimulusRefusal::new(
                    422,
                    "workflow_not_started",
                    format!(
                        "The workflow '{}' was not started: {e}",
                        request.route.workflow
                    ),
                ));
            }
        };
        if let Err(e) = self.receipts.complete(&key, &started.execution_id).await {
            tracing::warn!(error = %e, execution = %started.execution_id,
                "a stimulus started its run but its receipt was not completed");
        }
        Ok(StimulusAnswer::Accepted(
            self.receipt(stimulus_id, started.execution_id),
        ))
    }

    fn receipt(&self, stimulus_id: StimulusId, workflow_execution_id: String) -> StimulusReceipt {
        let html_url = self.web_origin.as_ref().map(|origin| {
            format!(
                "{}/dashboard/executions/{workflow_execution_id}?type=workflow",
                origin.trim_end_matches('/')
            )
        });
        StimulusReceipt {
            stimulus_id,
            workflow_execution_id,
            html_url,
        }
    }
}

/// A source is lowercase letters, digits and `-`; a key is 1 to 128
/// characters; a route names a workflow.
fn validate(request: &StimulusRequest) -> Result<(), StimulusRefusal> {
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
    let (name, version) = request.workflow_and_version();
    if name.trim().is_empty() || version.is_some_and(|v| v.trim().is_empty()) {
        return invalid("`route.workflow` must name a workflow: `<name>` or `<name>@<version>`.");
    }
    Ok(())
}

fn unavailable(e: anyhow::Error) -> StimulusRefusal {
    tracing::warn!(error = %e, "the stimulus receipts could not be read");
    StimulusRefusal::new(
        503,
        "receipts_unavailable",
        "The stimulus was not accepted: its idempotency key could not be checked. Send it again.",
    )
}

/// A receipt held in memory: its stimulus, its run once started, and when
/// it was received.
type HeldReceipt = (StimulusId, Option<String>, chrono::DateTime<chrono::Utc>);

/// Receipts held in memory, for a node with no database and for tests.
#[derive(Default)]
pub struct InMemoryStimulusReceipts {
    held: tokio::sync::Mutex<std::collections::HashMap<ReceiptKey, HeldReceipt>>,
}

impl InMemoryStimulusReceipts {
    /// Ages `key`'s receipt by `hours`, as if it were held that much earlier.
    pub async fn age(&self, key: &ReceiptKey, hours: i64) {
        if let Some(entry) = self.held.lock().await.get_mut(key) {
            entry.2 -= chrono::Duration::hours(hours);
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
        if let Some((id, execution, at)) = held.get(key) {
            if now - *at < chrono::Duration::hours(RECEIPT_TTL_HOURS) {
                return Ok(Reservation::Held {
                    stimulus_id: *id,
                    workflow_execution_id: execution.clone(),
                });
            }
        }
        held.insert(key.clone(), (stimulus_id, None, now));
        Ok(Reservation::Fresh)
    }

    async fn complete(&self, key: &ReceiptKey, workflow_execution_id: &str) -> anyhow::Result<()> {
        if let Some(entry) = self.held.lock().await.get_mut(key) {
            entry.1 = Some(workflow_execution_id.to_string());
        }
        Ok(())
    }

    async fn release(&self, key: &ReceiptKey) -> anyhow::Result<()> {
        self.held.lock().await.remove(key);
        Ok(())
    }
}

impl StimulusRequest {
    /// Splits `route.workflow` into its name and optional version.
    pub fn workflow_and_version(&self) -> (&str, Option<&str>) {
        match self.route.workflow.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (self.route.workflow.as_str(), None),
        }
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
