// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Output Handler Service (ADR-103)
//!
//! Application service that invokes the declared egress handler after an agent
//! execution completes.  Called by [`crate::application::execution::StandardExecutionService`]
//! immediately after `ExecutionCompleted` is published.
//!
//! ## Supported Variants
//!
//! | Variant | Status |
//! |---------|--------|
//! | `Agent` | Implemented — spawns child execution and polls to completion |
//! | `Webhook` | Implemented — HTTP POST via `reqwest` |
//! | `Container` | ADR-103 phase 2 — returns [`OutputHandlerError::NotYetImplemented`] |
//! | `McpTool` | ADR-103 phase 2 — returns [`OutputHandlerError::NotYetImplemented`] |
//!
//! Deferred variants MUST NOT panic the worker loop; they return a structured
//! [`OutputHandlerError::NotYetImplemented`] that maps to `gRPC UNIMPLEMENTED`
//! (HTTP 501 equivalent) at the daemon boundary and is surfaced on the
//! execution's status record when invoked from the async worker loop.
//!
//! ## Required/Optional Semantics
//!
//! When `required` is `true` on the handler config, an `Err` return from `invoke`
//! causes the caller to mark the execution as failed. When `required` is `false`
//! the caller logs the error but leaves the execution in the `Completed` state.

use crate::application::agent::AgentLifecycleService;
use crate::application::execution::{ExecutionService, StandardExecutionService};
use crate::application::work_apart;
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{ExecutionId, ExecutionInput, ExecutionStatus};
use crate::domain::output_handler::OutputHandlerConfig;
use crate::domain::runtime::platform_fault_of_a_run;
use crate::domain::shared_kernel::TenantId;
use crate::infrastructure::log_sanitizer::sanitize_url;
use crate::infrastructure::template_rendering::{self, MissingKey, NotRendered};
use anyhow::anyhow;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

/// Service-layer errors for [`OutputHandlerService`].
///
/// These map onto gRPC/HTTP status codes at the daemon boundary:
///
/// | Variant | gRPC | HTTP equivalent |
/// |---------|------|-----------------|
/// | [`OutputHandlerError::NotYetImplemented`] | `UNIMPLEMENTED` | `501 Not Implemented` |
/// | [`OutputHandlerError::Failed`]            | `INTERNAL`       | `500 Internal Server Error` |
#[derive(Debug, Error)]
pub enum OutputHandlerError {
    /// Handler variant is recognized but its implementation is deferred to a
    /// later ADR-103 phase. Returned by `Container` and `McpTool` variants
    /// today. MUST map to `501 Not Implemented` / gRPC `UNIMPLEMENTED` at the
    /// daemon boundary — never a panic.
    #[error("output handler not yet implemented: {0}")]
    NotYetImplemented(String),

    /// Handler invocation failed at runtime (network error, agent resolution
    /// failure, timeout, non-success HTTP status, etc.). Maps to gRPC
    /// `INTERNAL` / HTTP `500`. Holds what the run is told: what its person
    /// can mend, or the sentence of a fault of the platform.
    #[error("output handler failed: {0}")]
    Failed(String),
}

/// What stopped a handler, in a sentence of our own its person can act on.
#[derive(Debug, Error)]
#[error("{0}")]
struct HandlerRefusal(String);

/// A [`HandlerRefusal`] as an error, worded as `format!` words it.
macro_rules! refused {
    ($($said:tt)*) => {
        anyhow::Error::new(HandlerRefusal(format!($($said)*)))
    };
}

impl OutputHandlerError {
    /// `error` as the run `execution_id` is told it. One that is no refusal,
    /// of the handler or of the execution it starts, is a fault of the
    /// platform.
    fn of(execution_id: ExecutionId, error: &anyhow::Error) -> Self {
        let own = error
            .downcast_ref::<HandlerRefusal>()
            .map(ToString::to_string)
            .or_else(|| StandardExecutionService::own_sentence(error));
        Self::Failed(
            own.unwrap_or_else(|| platform_fault_of_a_run(execution_id, &format!("{error:#}"))),
        )
    }
}

/// Primary interface for dispatching output handlers after execution completes.
#[async_trait]
pub trait OutputHandlerService: Send + Sync {
    /// Invoke the configured egress handler and return the handler's output, if any.
    ///
    /// - For `Agent` handlers the return value is the child execution's final output.
    /// - For `Webhook` handlers it is `None`: the delivery's status is
    ///   recorded and the reply's body is never returned (ADR-103 D2).
    /// - `None` is returned when the handler produces no meaningful output.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler invocation fails. The caller decides whether
    /// to propagate the failure based on [`OutputHandlerConfig::is_required`].
    /// Invoke the configured output handler.
    ///
    /// `parent_execution_id` is the agent execution that produced `final_output`.
    /// When `None` (e.g. ContainerRun or ParallelAgents states that have no single
    /// agent execution), Agent-type handlers spawn a standalone execution instead
    /// of a child execution.
    async fn invoke(
        &self,
        config: &OutputHandlerConfig,
        final_output: &str,
        parent_execution_id: Option<&ExecutionId>,
        tenant_id: &TenantId,
        intent: Option<&str>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<String>, OutputHandlerError>;
}

/// Production implementation of [`OutputHandlerService`].
pub struct StandardOutputHandlerService {
    execution_service: Arc<dyn ExecutionService>,
    agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
    event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    /// Where a webhook header's `${secret:PATH#FIELD}` is read (zaru
    /// ITEM-1473). Unset: a header naming one is refused.
    header_secrets: Option<HeaderSecrets>,
}

/// The run's workspace secrets a webhook header reads, and who may read
/// them (zaru ITEM-1473; aegis-architecture ITEM-40).
struct HeaderSecrets {
    store: Arc<crate::infrastructure::secrets_manager::SecretsManager>,
    proposed: Arc<dyn crate::domain::proposed_run::ProposedRuns>,
    readers: Arc<dyn crate::domain::workspace_secrets::SecretReaders>,
}

impl StandardOutputHandlerService {
    pub fn new(
        execution_service: Arc<dyn ExecutionService>,
        agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
        event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    ) -> Self {
        Self {
            execution_service,
            agent_lifecycle_service,
            event_bus,
            header_secrets: None,
        }
    }

    /// Read a webhook header's `${secret:PATH#FIELD}` from the run's own
    /// workspace secrets (zaru ITEM-1473): never in a proposed or shadow
    /// run, and in a team's workspace only in a run its owner or an admin
    /// started (aegis-architecture ITEM-40).
    pub fn with_header_secrets(
        mut self,
        store: Arc<crate::infrastructure::secrets_manager::SecretsManager>,
        proposed: Arc<dyn crate::domain::proposed_run::ProposedRuns>,
        readers: Arc<dyn crate::domain::workspace_secrets::SecretReaders>,
    ) -> Self {
        self.header_secrets = Some(HeaderSecrets {
            store,
            proposed,
            readers,
        });
        self
    }

    /// Deliver a webhook handler (ADR-103 D2; zaru ITEM-1473). The URL's host
    /// must be one the declaring agent admits in its manifest's network
    /// policy, which denies by default (ADR-169 D1). Header secrets are
    /// read at delivery. Every refusal comes before any connection.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_webhook_output(
        &self,
        url: &str,
        method: &str,
        headers: &std::collections::HashMap<String, String>,
        body_template: Option<&str>,
        final_output: &str,
        timeout_seconds: Option<u64>,
        parent_execution_id: Option<&ExecutionId>,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> anyhow::Result<Option<String>> {
        let policy = self
            .declaring_agent_network(parent_execution_id, tenant_id)
            .await?;
        webhook_host_allowed(url, &policy)?;
        let (headers, values) = self
            .resolve_header_secrets(headers, tenant_id, workflow_execution_id)
            .await?;
        invoke_webhook_handler(
            url,
            method,
            &headers,
            body_template,
            final_output,
            timeout_seconds,
            tenant_id,
        )
        .await
        .map_err(|e| {
            let said = crate::domain::workspace_secrets::scrub(&e.to_string(), &values);
            if e.is::<HandlerRefusal>() {
                refused!("{said}")
            } else {
                anyhow!("{said}")
            }
        })
    }

    /// The network policy of the agent whose execution produced the output;
    /// one that admits nothing when there is none.
    async fn declaring_agent_network(
        &self,
        parent_execution_id: Option<&ExecutionId>,
        tenant_id: &TenantId,
    ) -> anyhow::Result<crate::domain::network_policy::NetworkPolicy> {
        let Some(parent) = parent_execution_id else {
            return Ok(crate::domain::network_policy::NetworkPolicy::deny_all());
        };
        let execution = self
            .execution_service
            .get_execution_for_tenant(tenant_id, *parent)
            .await
            .map_err(|e| {
                anyhow!("the execution whose output this webhook delivers could not be read: {e}")
            })?;
        let agent = self
            .agent_lifecycle_service
            .get_agent_for_tenant(tenant_id, execution.agent_id)
            .await
            .map_err(|e| anyhow!("the agent that declares this webhook could not be read: {e}"))?;
        Ok(agent
            .manifest
            .spec
            .security
            .map(|security| security.network)
            .unwrap_or_default())
    }

    /// The headers with each `${secret:PATH#FIELD}` filled in from the
    /// run's workspace secrets, and the values read, so a refusal can be
    /// scrubbed of them. A header naming none is sent as declared.
    #[allow(clippy::type_complexity)]
    async fn resolve_header_secrets(
        &self,
        headers: &std::collections::HashMap<String, String>,
        tenant_id: &TenantId,
        run: Option<uuid::Uuid>,
    ) -> anyhow::Result<(
        std::collections::HashMap<String, String>,
        std::collections::HashMap<crate::domain::workspace_secrets::SecretRef, String>,
    )> {
        let mut wanted = Vec::new();
        for value in headers.values() {
            wanted.extend(header_secret_references(value)?.into_iter().map(|(_, r)| r));
        }
        let mut values = std::collections::HashMap::new();
        if wanted.is_empty() {
            return Ok((headers.clone(), values));
        }
        let Some(secrets) = self.header_secrets.as_ref() else {
            return Err(refused!(
                "this node has no secret store for a webhook header's secret reference"
            ));
        };
        let Some(run) = run else {
            return Err(refused!(
                "a webhook outside a workflow run reads no secret for its headers"
            ));
        };
        match secrets.proposed.vault_refusal(tenant_id, run).await {
            Ok(None) => {}
            Ok(Some(refusal)) => return Err(refused!("{refusal}")),
            Err(_) => {
                return Err(anyhow!(
                    "the webhook's run could not be read, so no secret is read for its headers"
                ))
            }
        }
        if tenant_id.is_system() || !(tenant_id.is_team() || tenant_id.as_str().starts_with("u-")) {
            return Err(refused!(
                "only a workspace's own run may name a secret in a webhook header"
            ));
        }
        if tenant_id.is_team() {
            match secrets.readers.read_refusal(tenant_id, run).await {
                Ok(None) => {}
                Ok(Some(refusal)) => return Err(refused!("{refusal}")),
                Err(_) => {
                    return Err(anyhow!(
                        "who started the webhook's run could not be read, so no secret is read for its headers"
                    ))
                }
            }
        }
        for r in wanted {
            if values.contains_key(&r) {
                continue;
            }
            let at = r.location(tenant_id);
            let read = secrets
                .store
                .read_secret_field(
                    &at.effective_mount(),
                    at.path(),
                    &r.field,
                    &crate::domain::secrets::AccessContext::system("aegis-webhook-header-secrets"),
                )
                .await
                .map_err(|_| {
                    refused!(
                        "the webhook header's secret {}#{} could not be read from the workspace's secrets/",
                        r.path,
                        r.field
                    )
                })?;
            values.insert(r, read.expose().to_string());
        }
        let mut rendered = std::collections::HashMap::new();
        for (name, value) in headers {
            rendered.insert(name.clone(), render_header_secrets(value, &values)?);
        }
        Ok((rendered, values))
    }
}

/// Whether a rule of `policy` names the webhook's host, on its port and for
/// its protocol (zaru ITEM-1473; ADR-169 D1): `https` under a `tls` rule or a
/// terminated `http` one, `http` under a plain `http` rule. A policy with no
/// such rule allows nothing. `any_public_host` names no host, and only a
/// run's context may grant it, so it admits no webhook.
pub(crate) fn webhook_host_allowed(
    url: &str,
    policy: &crate::domain::network_policy::NetworkPolicy,
) -> anyhow::Result<()> {
    use crate::domain::network_policy::{EgressTarget, Protocol, TlsMode};
    let shown = sanitize_url(url);
    let parsed =
        reqwest::Url::parse(url).map_err(|_| refused!("Webhook URL '{shown}' is not a URL"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| refused!("Webhook URL '{shown}' refused: it names no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let port = parsed.port_or_known_default().unwrap_or_default();
    let encrypted = parsed.scheme() == "https";
    let admitted = policy.egress.iter().any(|rule| {
        let protocol = match rule.protocol {
            Some(Protocol::Tls) => encrypted,
            Some(Protocol::Http) => encrypted == (rule.tls == TlsMode::Terminate),
            _ => false,
        };
        let named = matches!(&rule.target, EgressTarget::Host(pattern) if pattern.matches(&host));
        named && protocol && rule.ports.contains(&port)
    });
    if admitted {
        Ok(())
    } else {
        Err(refused!(
            "Webhook host '{host}' refused: no egress rule of spec.security.network in the agent that declares this webhook names it on port {port} for {}, and a webhook is delivered only to a host its agent declares",
            parsed.scheme()
        ))
    }
}

/// Every `${secret:PATH#FIELD}` in a webhook header value, with its byte
/// range; a malformed reference is an error naming it (zaru ITEM-1473).
fn header_secret_references(
    text: &str,
) -> anyhow::Result<
    Vec<(
        std::ops::Range<usize>,
        crate::domain::workspace_secrets::SecretRef,
    )>,
> {
    const OPEN: &str = "${secret:";
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(open) = text[from..].find(OPEN).map(|i| i + from) {
        let Some(close) = text[open..].find('}').map(|i| i + open) else {
            return Err(refused!(
                "a webhook header's secret reference is not closed"
            ));
        };
        let inner = text[open + OPEN.len()..close].trim();
        let r = crate::domain::workspace_secrets::SecretRef::parse(inner).ok_or_else(|| {
            refused!(
                "the webhook header's secret reference '{inner}' must be PATH#FIELD, the path under the workspace's secrets/"
            )
        })?;
        out.push((open..close + 1, r));
        from = close + 1;
    }
    Ok(out)
}

/// `text` with each `${secret:PATH#FIELD}` replaced by its value.
fn render_header_secrets(
    text: &str,
    values: &std::collections::HashMap<crate::domain::workspace_secrets::SecretRef, String>,
) -> anyhow::Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (range, r) in header_secret_references(text)? {
        out.push_str(&text[last..range.start]);
        out.push_str(values.get(&r).ok_or_else(|| {
            anyhow!(
                "the webhook header's secret {}#{} was not read",
                r.path,
                r.field
            )
        })?);
        last = range.end;
    }
    out.push_str(&text[last..]);
    Ok(out)
}

#[async_trait]
impl OutputHandlerService for StandardOutputHandlerService {
    async fn invoke(
        &self,
        config: &OutputHandlerConfig,
        final_output: &str,
        parent_execution_id: Option<&ExecutionId>,
        tenant_id: &TenantId,
        intent: Option<&str>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<String>, OutputHandlerError> {
        let handler_type = config.handler_type_name();

        // The handler's start and outcome go on the workflow run it belongs
        // to, so the run's logs say what its handler did, `required: false`
        // included; outside a workflow, on the agent execution whose output
        // it handles; with neither, on an id of their own.
        let correlation_id = workflow_execution_id
            .map(ExecutionId)
            .or_else(|| parent_execution_id.copied())
            .unwrap_or_default();

        self.event_bus
            .publish_execution_event(ExecutionEvent::OutputHandlerStarted {
                execution_id: correlation_id,
                handler_type: handler_type.to_string(),
            });

        let result: Result<Option<String>, OutputHandlerError> = match config {
            OutputHandlerConfig::Agent {
                agent_id,
                input_template,
                timeout_seconds,
                ..
            } => invoke_agent_handler(
                &self.execution_service,
                &self.agent_lifecycle_service,
                agent_id,
                input_template.as_deref(),
                final_output,
                parent_execution_id.copied(),
                *timeout_seconds,
                intent,
                tenant_id,
                workflow_execution_id,
            )
            .await
            .map_err(|e| OutputHandlerError::of(correlation_id, &e)),

            // ADR-103 phase 2: Container and McpTool variants are declared in
            // the domain type for forward compatibility but their executors
            // are not yet implemented. Return a structured error instead of
            // a `todo!()` panic so user-supplied agent YAMLs referencing
            // these variants fail cleanly at the execution boundary rather
            // than crashing the worker loop.
            OutputHandlerConfig::Container { .. } => Err(OutputHandlerError::NotYetImplemented(
                "Container output handler is not implemented yet".into(),
            )),

            OutputHandlerConfig::McpTool { .. } => Err(OutputHandlerError::NotYetImplemented(
                "McpTool output handler is not implemented yet".into(),
            )),

            OutputHandlerConfig::Webhook {
                url,
                method,
                headers,
                body_template,
                timeout_seconds,
                ..
            } => self
                .deliver_webhook_output(
                    url,
                    method,
                    headers,
                    body_template.as_deref(),
                    final_output,
                    *timeout_seconds,
                    parent_execution_id,
                    tenant_id,
                    workflow_execution_id,
                )
                .await
                .map_err(|e| OutputHandlerError::of(correlation_id, &e)),
        };

        match &result {
            Ok(output) => {
                self.event_bus
                    .publish_execution_event(ExecutionEvent::OutputHandlerCompleted {
                        execution_id: correlation_id,
                        handler_type: handler_type.to_string(),
                        result: output.clone(),
                    });
            }
            Err(e) => {
                self.event_bus
                    .publish_execution_event(ExecutionEvent::OutputHandlerFailed {
                        execution_id: correlation_id,
                        handler_type: handler_type.to_string(),
                        error: e.to_string(),
                    });
            }
        }

        result
    }
}

/// The internal service a rootless output handler runs as (AEGIS
/// security-audits/015, D); it acts for the workflow's starter when it names
/// the workflow execution, and for no person otherwise.
pub const OUTPUT_HANDLER_SERVICE: &str = "aegis-output-handler";

/// The context a rootless output handler starts in, unless its agent's
/// manifest names one: the agent runtime's, never the operator's.
const OUTPUT_HANDLER_SECURITY_CONTEXT: &str = "aegis-system-agent-runtime";

/// Spawn an execution for the named agent and poll until it completes.
///
/// When `parent_execution_id` is `Some`, the execution is spawned as a child of
/// that parent (preserving hierarchy). When `None` (e.g. output handler on a
/// ContainerRun state that has no agent execution), a standalone root execution
/// is created instead, as [`OUTPUT_HANDLER_SERVICE`] in the workflow execution
/// `workflow_execution_id` names, so it acts for that workflow's starter.
#[allow(clippy::too_many_arguments)]
async fn invoke_agent_handler(
    execution_service: &Arc<dyn ExecutionService>,
    agent_lifecycle_service: &Arc<dyn AgentLifecycleService>,
    agent_id_str: &str,
    input_template: Option<&str>,
    final_output: &str,
    parent_execution_id: Option<ExecutionId>,
    timeout_seconds: Option<u64>,
    intent: Option<&str>,
    tenant_id: &TenantId,
    workflow_execution_id: Option<uuid::Uuid>,
) -> anyhow::Result<Option<String>> {
    // Resolve the agent by name or ID among the agents the workflow's tenant
    // sees: its own and every global one (AEGIS security-audits/015 §7).
    let agents = agent_lifecycle_service
        .list_agents_visible_for_tenant(tenant_id)
        .await?;

    let agent = agents
        .into_iter()
        .find(|a| a.name == agent_id_str || a.id.0.to_string() == agent_id_str)
        .ok_or_else(|| refused!("Output handler agent '{}' not found", agent_id_str))?;

    // Build the execution input. The synthetic payload must include `tenant_id`
    // because `StandardExecutionService::resolve_tenant_from_payload` requires it,
    // and the rendered prompt text is routed through `workflow_input` so
    // `extract_user_input` returns it as a `Value::String` for `{{input}}` rendering.
    let rendered_input = if let Some(template) = input_template {
        // Render the Handlebars template against `{ "output": final_output, "intent": ... }`.
        let ctx = serde_json::json!({
            "output": final_output,
            "intent": intent.unwrap_or(""),
        });
        render_handler_template(tenant_id, template, ctx).await?
    } else {
        final_output.to_string()
    };

    let input_value = serde_json::json!({
        "tenant_id": tenant_id.to_string(),
        "workflow_input": rendered_input,
    });

    let exec_input = ExecutionInput {
        intent: None,
        input: input_value,
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id,
        attachments: Vec::new(),
    };

    // In a task of its own: a cancel of the run gives this handler up at any
    // point, and a start cut off after its record was saved would leave a
    // record that reads running and that nobody runs. The start finishes, and
    // finds the cancel itself.
    let starter = execution_service.clone();
    let handler_agent_id = agent.id;
    let child_exec_id = tokio::spawn(async move {
        if let Some(parent_id) = parent_execution_id {
            starter
                .start_child_execution(handler_agent_id, exec_input, parent_id)
                .await
        } else {
            starter
                .start_execution(
                    handler_agent_id,
                    exec_input,
                    OUTPUT_HANDLER_SECURITY_CONTEXT.to_string(),
                    Some(&crate::domain::iam::UserIdentity::internal_service(
                        OUTPUT_HANDLER_SERVICE,
                    )),
                )
                .await
        }
    })
    .await
    .map_err(|e| anyhow!("the start of the output handler's agent did not finish: {e}"))??;

    // Poll for completion with configurable timeout (default: 300 seconds).
    let timeout_secs =
        timeout_seconds.unwrap_or(crate::domain::output_handler::DEFAULT_AGENT_HANDLER_SECONDS);
    let poll_interval_ms = 500u64;
    let max_attempts = (timeout_secs * 1000) / poll_interval_ms;

    for _ in 0..max_attempts {
        let exec = match execution_service
            .get_execution_for_tenant(tenant_id, child_exec_id)
            .await
        {
            Ok(exec) => exec,
            Err(e) => {
                give_up_handler_agent(execution_service, tenant_id, child_exec_id).await;
                return Err(e);
            }
        };
        match exec.status {
            ExecutionStatus::Completed => {
                let output = exec.iterations().last().and_then(|it| it.output.clone());
                return Ok(output);
            }
            ExecutionStatus::Failed | ExecutionStatus::Cancelled => {
                return Err(refused!(
                    "Output handler agent execution {} failed or was cancelled",
                    child_exec_id
                ));
            }
            _ => {
                tokio::time::sleep(Duration::from_millis(poll_interval_ms)).await;
            }
        }
    }

    give_up_handler_agent(execution_service, tenant_id, child_exec_id).await;
    Err(refused!(
        "Output handler agent execution timed out after {} seconds",
        timeout_secs
    ))
}

/// Cancel the agent of a handler that no longer waits for it, and what it
/// started. The handler fails for its own reason, whatever becomes of this.
async fn give_up_handler_agent(
    execution_service: &Arc<dyn ExecutionService>,
    tenant_id: &TenantId,
    agent_execution: ExecutionId,
) {
    if let Err(e) = execution_service
        .cancel_execution_for_tenant(tenant_id, agent_execution)
        .await
    {
        tracing::warn!(execution_id = %agent_execution, error = %e, "The agent of an output handler that gave up was not cancelled in full");
    }
}

/// `template` rendered with `data`. A missing key fails (AEGIS DEC-31 c3,
/// CLAUSE-474), and the handler is handed the error placeholder, never a blank
/// or the raw output. A template over a limit ([`template_rendering`]) fails
/// the handler. It renders in `tenant_id`'s turn, apart from the threads that
/// serve everybody.
async fn render_handler_template(
    tenant_id: &TenantId,
    template: &str,
    data: serde_json::Value,
) -> anyhow::Result<String> {
    let template = template.to_string();
    let render = move || match template_rendering::render(&template, &data, MissingKey::Fails) {
        Ok(text) => Ok(text),
        Err(NotRendered::Refused(refusal)) => Err(refused!(
            "the output handler's template cannot be used: {refusal}"
        )),
        Err(NotRendered::Failed(e)) => Ok(
            crate::infrastructure::prompt_template_engine::render_error_placeholder(&template, &e),
        ),
    };
    work_apart::run(tenant_id, render).await?
}

/// POST final output to a webhook URL using `reqwest`.
async fn invoke_webhook_handler(
    url: &str,
    method: &str,
    headers: &std::collections::HashMap<String, String>,
    body_template: Option<&str>,
    final_output: &str,
    timeout_seconds: Option<u64>,
    tenant_id: &TenantId,
) -> anyhow::Result<Option<String>> {
    // Render the body template if provided.
    let body = if let Some(template) = body_template {
        let ctx = serde_json::json!({ "output": final_output });
        render_handler_template(tenant_id, template, ctx).await?
    } else {
        final_output.to_string()
    };

    let timeout = Duration::from_secs(
        timeout_seconds.unwrap_or(crate::domain::output_handler::DEFAULT_WEBHOOK_SECONDS),
    );

    // ADR-103 D2 (ITEM-1473): the orchestrator delivers only to public
    // addresses. The host is resolved once, every answer is checked, and the
    // connection is pinned to those answers, so a second DNS answer cannot
    // move it onto an internal address; redirects are not followed.
    let (url, host, addrs) = webhook_destination(url).await?;
    let status = deliver_webhook(url, &host, &addrs, method, headers, body, timeout).await?;

    // ADR-103 D2: the state's output is left unchanged and only the delivery
    // is recorded. Returning the reply as the output let an agent author read
    // back whatever the orchestrator could reach (ITEM-1473).
    tracing::info!(host = %host, status = %status, "webhook delivered");
    Ok(None)
}

/// Deliver `body` to a destination `webhook_destination` already checked,
/// pinned to its resolved `addrs` with no redirect followed, and answer the
/// reply's status (ADR-103 D2; ITEM-1473). The reply's body is never read.
async fn deliver_webhook(
    url: reqwest::Url,
    host: &str,
    addrs: &[std::net::SocketAddr],
    method: &str,
    headers: &std::collections::HashMap<String, String>,
    body: String,
    timeout: Duration,
) -> anyhow::Result<reqwest::StatusCode> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, addrs)
        .build()
        .map_err(|e| anyhow!("Failed to build HTTP client: {}", e))?;

    let mut request_builder = match method.to_uppercase().as_str() {
        "POST" => client.post(url),
        "PUT" => client.put(url),
        "PATCH" => client.patch(url),
        other => {
            return Err(refused!(
                "Unsupported webhook HTTP method '{}': expected POST, PUT, or PATCH",
                other
            ));
        }
    };

    for (key, value) in headers {
        request_builder = request_builder.header(key.as_str(), value.as_str());
    }

    let response = request_builder
        .header("Content-Type", "text/plain")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            let why = if e.is_timeout() {
                "the receiver did not answer in time"
            } else if e.is_connect() {
                "no connection to the receiver could be made"
            } else if e.is_builder() {
                "one of its headers is not a valid header"
            } else {
                "the connection to the receiver broke"
            };
            // The URL can carry a credential.
            let error = e.without_url();
            tracing::warn!(host, %error, "a webhook was not delivered");
            refused!("Webhook delivery failed: {why}")
        })?;

    if !response.status().is_success() {
        return Err(refused!(
            "Webhook returned non-success status: {}",
            response.status()
        ));
    }

    Ok(response.status())
}

/// Whether a webhook may not be delivered to `ip` (ADR-103 D2; ITEM-1473):
/// loopback, private, link-local (the cloud metadata address among them),
/// carrier-grade NAT, unspecified, multicast, broadcast, documentation,
/// benchmarking and reserved IPv4 ranges, their IPv6 counterparts, and the
/// IPv4-mapped and NAT64 forms of any IPv4 address forbidden here.
pub(crate) fn webhook_ip_is_forbidden(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return webhook_ip_is_forbidden(IpAddr::V4(v4));
            }
            let s = v6.segments();
            if s[0] == 0x64 && s[1] == 0xff9b && s[2..6].iter().all(|x| *x == 0) {
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                return webhook_ip_is_forbidden(IpAddr::V4(Ipv4Addr::new(a, b, c, d)));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xffc0) == 0xfec0
                || (s[0] == 0x2001 && s[1] == 0x0db8)
        }
    }
}

/// Parse a webhook URL, resolve its host and refuse it unless its scheme is
/// http or https and every address it resolves to is public (ADR-103 D2;
/// ITEM-1473). Returns the URL, its host and the addresses the delivery is
/// pinned to.
async fn webhook_destination(
    url: &str,
) -> anyhow::Result<(reqwest::Url, String, Vec<std::net::SocketAddr>)> {
    // A refusal names the URL as sanitize_url shows it: a webhook URL can
    // carry a credential in its user info or query (credential_log_corpus).
    let shown = sanitize_url(url);
    let parsed =
        reqwest::Url::parse(url).map_err(|_| refused!("Webhook URL '{shown}' is not a URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(refused!(
            "Webhook URL '{shown}' refused: its scheme '{}' is not http or https",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| refused!("Webhook URL '{shown}' refused: it names no host"))?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| refused!("Webhook URL '{shown}' refused: it names no port"))?;
    let lookup = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((lookup, port))
        .await
        .map_err(|_| refused!("Webhook host '{host}' refused: it did not resolve"))?
        .collect();
    if addrs.is_empty() {
        return Err(refused!(
            "Webhook host '{host}' refused: it resolved to no address"
        ));
    }
    if let Some(internal) = addrs.iter().find(|addr| webhook_ip_is_forbidden(addr.ip())) {
        return Err(refused!(
            "Webhook host '{host}' refused: it resolves to {}, an internal address \
             (loopback, private, link-local or reserved)",
            internal.ip()
        ));
    }
    Ok((parsed, host, addrs))
}

#[cfg(test)]
mod tests {
    //! Tests for the synthetic execution payload built by `invoke_agent_handler`.
    //!
    //! These tests exist to lock in the regression fix for the output handler bug
    //! where `StandardExecutionService::resolve_tenant_from_payload` rejected the
    //! synthetic input because the payload was a bare JSON string with no
    //! `tenant_id` field. The current contract is that the synthetic payload is a
    //! JSON object containing `tenant_id` (so tenant resolution succeeds) and
    //! `workflow_input` (so the formatter agent receives the rendered prompt
    //! through the same channel as workflow-driven executions).
    use super::*;
    use crate::application::agent::AgentLifecycleService;
    use crate::domain::agent::{
        Agent, AgentId, AgentManifest, AgentSpec, AgentStatus, ImagePullPolicy, ManifestMetadata,
        RuntimeConfig, TaskConfig,
    };
    use crate::domain::execution::{Execution, ExecutionStatus, Iteration, IterationStatus};
    use crate::domain::shared_kernel::TenantId;
    use crate::infrastructure::event_bus::DomainEvent;
    use anyhow::Result;
    use async_trait::async_trait;
    use chrono::Utc;
    use futures::Stream;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::Mutex;

    fn test_agent(name: &str) -> Agent {
        let manifest = AgentManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "Agent".to_string(),
            metadata: ManifestMetadata {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                description: None,
                labels: std::collections::HashMap::new(),
                annotations: std::collections::HashMap::new(),
            },
            spec: AgentSpec {
                runtime: RuntimeConfig {
                    language: Some("python".to_string()),
                    version: Some("3.11".to_string()),
                    image: None,
                    image_pull_policy: ImagePullPolicy::IfNotPresent,
                    isolation: "inherit".to_string(),
                    model: "default".to_string(),
                    temperature: None,
                },
                task: Some(TaskConfig {
                    instruction: Some("noop".to_string()),
                    prompt_template: None,
                    input_data: None,
                }),
                context: vec![],
                contexts: Vec::new(),
                execution: None,
                security: None,
                default_schedule: None,
                tools: vec![],
                env: std::collections::HashMap::new(),
                volumes: vec![],
                advanced: None,
                input_schema: None,
                security_context: None,
                output_handler: None,
                program: None,
                profile: None,
            },
        };
        let now = Utc::now();
        Agent {
            id: AgentId::new(),
            tenant_id: TenantId::default(),
            scope: crate::domain::agent::AgentScope::default(),
            name: name.to_string(),
            manifest,
            status: AgentStatus::Active,
            created_at: now,
            updated_at: now,
        }
    }

    /// Lifecycle service that returns a single test agent matching `agent_name`.
    struct OneAgentLifecycle {
        agent: Agent,
        /// When set, the one tenant that sees the agent (a tenant's own
        /// handler agent): every other tenant, the system tenant included,
        /// sees none.
        only_for: Option<TenantId>,
    }

    #[async_trait]
    impl AgentLifecycleService for OneAgentLifecycle {
        async fn list_agent_versions_by_name(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: &str,
        ) -> anyhow::Result<Vec<crate::domain::agent::Agent>> {
            Ok(Vec::new())
        }

        async fn change_agent_status(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: &str,
            _: Option<&str>,
            _: crate::domain::agent::AgentStatus,
        ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>>
        {
            Ok(crate::domain::repository::StatusChange::NotFound)
        }

        async fn deploy_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _manifest: AgentManifest,
            _force: bool,
            _scope: crate::domain::agent::AgentScope,
            _caller_identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<AgentId> {
            unimplemented!("not exercised")
        }
        async fn get_agent_for_tenant(&self, _tenant_id: &TenantId, _id: AgentId) -> Result<Agent> {
            Ok(self.agent.clone())
        }
        async fn update_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: AgentId,
            _manifest: AgentManifest,
        ) -> Result<()> {
            unimplemented!("not exercised")
        }
        async fn list_agents_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
            Ok(vec![self.agent.clone()])
        }
        async fn list_agents_visible_for_tenant(&self, tenant_id: &TenantId) -> Result<Vec<Agent>> {
            match &self.only_for {
                Some(only) if only != tenant_id => Ok(Vec::new()),
                _ => Ok(vec![self.agent.clone()]),
            }
        }
        async fn lookup_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
        ) -> Result<Option<AgentId>> {
            Ok(Some(self.agent.id))
        }
        async fn lookup_agent_visible_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
        ) -> Result<Option<AgentId>> {
            Ok(Some(self.agent.id))
        }
        async fn list_versions_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _agent_id: AgentId,
        ) -> Result<Vec<crate::domain::repository::AgentVersion>> {
            Ok(vec![])
        }
        async fn lookup_agent_for_tenant_with_version(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
            _version: &str,
        ) -> Result<Option<AgentId>> {
            Ok(Some(self.agent.id))
        }
    }

    /// Captures the `ExecutionInput` passed to `start_execution` /
    /// `start_child_execution`, then reports the spawned execution as
    /// `Completed` so the polling loop in `invoke_agent_handler` exits
    /// immediately.
    struct CapturingExecutionService {
        captured: Mutex<Vec<ExecutionInput>>,
        /// The context and the caller of each top-level start.
        started_as: Mutex<Vec<(String, Option<crate::domain::iam::UserIdentity>)>>,
        exec_id: ExecutionId,
        tenant_id: TenantId,
        agent_id: Mutex<Option<AgentId>>,
    }

    impl CapturingExecutionService {
        fn new(tenant_id: TenantId) -> Self {
            Self {
                captured: Mutex::new(Vec::new()),
                started_as: Mutex::new(Vec::new()),
                exec_id: ExecutionId::new(),
                tenant_id,
                agent_id: Mutex::new(None),
            }
        }

        fn captured_inputs(&self) -> Vec<ExecutionInput> {
            self.captured.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ExecutionService for CapturingExecutionService {
        async fn start_execution(
            &self,
            agent_id: AgentId,
            input: ExecutionInput,
            security_context_name: String,
            identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<ExecutionId> {
            *self.agent_id.lock().unwrap() = Some(agent_id);
            self.captured.lock().unwrap().push(input);
            self.started_as
                .lock()
                .unwrap()
                .push((security_context_name, identity.cloned()));
            Ok(self.exec_id)
        }

        async fn start_execution_with_id(
            &self,
            execution_id: ExecutionId,
            agent_id: AgentId,
            input: ExecutionInput,
            _security_context_name: String,
            _identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<ExecutionId> {
            *self.agent_id.lock().unwrap() = Some(agent_id);
            self.captured.lock().unwrap().push(input);
            Ok(execution_id)
        }

        async fn start_child_execution(
            &self,
            agent_id: AgentId,
            input: ExecutionInput,
            _parent_execution_id: ExecutionId,
        ) -> Result<ExecutionId> {
            *self.agent_id.lock().unwrap() = Some(agent_id);
            self.captured.lock().unwrap().push(input);
            Ok(self.exec_id)
        }

        async fn get_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            id: ExecutionId,
        ) -> Result<Execution> {
            let agent_id = self.agent_id.lock().unwrap().unwrap_or_default();
            let mut exec = Execution::new_with_id(
                id,
                agent_id,
                ExecutionInput {
                    intent: None,
                    input: serde_json::Value::Null,
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                1,
                "aegis-system-operator".to_string(),
            );
            exec.tenant_id = self.tenant_id.clone();
            exec.status = ExecutionStatus::Completed;
            exec.iterations.push(Iteration {
                number: 1,
                status: IterationStatus::Success,
                action: "format".to_string(),
                output: Some("formatted-output".to_string()),
                validation_results: None,
                error: None,
                code_changes: None,
                started_at: Utc::now(),
                ended_at: Some(Utc::now()),
                llm_interactions: Vec::new(),
                trajectory: None,
                policy_violations: Vec::new(),
                produced_files: Vec::new(),
                exhausted: None,
            });
            Ok(exec)
        }

        async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
            self.get_execution_for_tenant(&self.tenant_id, id).await
        }

        async fn get_iterations_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _exec_id: ExecutionId,
        ) -> Result<Vec<Iteration>> {
            Ok(Vec::new())
        }

        async fn cancel_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            unimplemented!("not exercised")
        }

        async fn stream_execution(
            &self,
            _id: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<crate::domain::events::ExecutionEvent>> + Send>>>
        {
            unimplemented!("not exercised")
        }

        async fn stream_agent_events(
            &self,
            _id: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            unimplemented!("not exercised")
        }

        async fn list_executions_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _agent_id: Option<AgentId>,
            _workflow_id: Option<crate::domain::workflow::WorkflowId>,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<Execution>> {
            Ok(Vec::new())
        }

        async fn delete_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            unimplemented!("not exercised")
        }

        async fn record_llm_interaction(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _interaction: crate::domain::execution::LlmInteraction,
        ) -> Result<()> {
            Ok(())
        }

        async fn store_iteration_trajectory(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _trajectory: Vec<crate::domain::execution::TrajectoryStep>,
        ) -> Result<()> {
            Ok(())
        }
    }

    /// Regression test for the bug where `OutputHandlerService::invoke_agent_handler`
    /// produced an `ExecutionInput.input` of `Value::String(...)` with no
    /// `tenant_id` field, causing `StandardExecutionService::start_execution` to
    /// reject the synthetic payload with "Missing required tenant_id in
    /// execution payload" and mark the parent workflow as Failed even though
    /// the upstream EXECUTE_CODE state had succeeded (observed on workflow
    /// execution f11d1b1e-7e38-4f99-977b-a0450e9e5a44).
    ///
    /// The fix wraps the rendered prompt in a JSON object carrying `tenant_id`
    /// (so tenant resolution succeeds) and `workflow_input` (so
    /// `extract_user_input` returns the prompt text verbatim for
    /// `{{input}}` rendering).
    /// AEGIS security-audits/015, D: an output handler with no parent
    /// execution (a ParallelAgents or ContainerRun state's) starts in the
    /// agent runtime's context, by the output-handler service, naming the
    /// workflow execution it belongs to, so it acts for that workflow's
    /// starter; with no workflow it acts for no person. Never as operator.
    #[tokio::test]
    async fn a_rootless_output_handler_runs_in_agent_runtime_as_workflow_starter_or_output_handler_service_never_operator(
    ) {
        let agent_name = "test-formatter";
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        let workflow_execution_id = uuid::Uuid::new_v4();
        for workflow in [Some(workflow_execution_id), None] {
            let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
                agent: test_agent(agent_name),
                only_for: None,
            });
            let capturing = Arc::new(CapturingExecutionService::new(tenant.clone()));
            let exec_svc: Arc<dyn ExecutionService> = capturing.clone();

            invoke_agent_handler(
                &exec_svc,
                &lifecycle,
                agent_name,
                None,
                "raw-final-output",
                None,
                Some(5),
                None,
                &tenant,
                workflow,
            )
            .await
            .expect("the handler runs");

            let input = &capturing.captured_inputs()[0];
            assert_eq!(input.workflow_execution_id, workflow);
            let (context, caller) = capturing.started_as.lock().unwrap()[0].clone();
            assert_eq!(context, "aegis-system-agent-runtime", "{workflow:?}");
            assert_eq!(
                caller.map(|c| c.identity_kind),
                Some(crate::domain::iam::IdentityKind::ServiceAccount {
                    client_id: "aegis-output-handler".to_string()
                }),
                "{workflow:?}"
            );
        }
    }

    /// AEGIS security-audits/015 §7, step 2: a tenant's own handler agent is
    /// found in the tenant the workflow runs in, not only among the system
    /// tenant's agents ("Output handler agent 'gate015-echo' not found").
    #[tokio::test]
    async fn a_tenants_own_output_handler_agent_is_found_in_its_tenant() {
        let agent_name = "tenant-formatter";
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
            agent: test_agent(agent_name),
            only_for: Some(tenant.clone()),
        });
        let capturing = Arc::new(CapturingExecutionService::new(tenant.clone()));
        let exec_svc: Arc<dyn ExecutionService> = capturing.clone();

        invoke_agent_handler(
            &exec_svc,
            &lifecycle,
            agent_name,
            None,
            "raw-final-output",
            None,
            Some(5),
            None,
            &tenant,
            Some(uuid::Uuid::new_v4()),
        )
        .await
        .expect("the tenant's handler agent is found and runs");
        assert_eq!(capturing.captured_inputs().len(), 1);
    }

    #[tokio::test]
    async fn invoke_agent_handler_embeds_tenant_id_and_workflow_input_in_synthetic_payload() {
        let agent_name = "test-formatter";
        let agent = test_agent(agent_name);
        let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
            agent,
            only_for: None,
        });
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");

        let capturing = Arc::new(CapturingExecutionService::new(tenant.clone()));
        let exec_svc: Arc<dyn ExecutionService> = capturing.clone();

        let _ = invoke_agent_handler(
            &exec_svc,
            &lifecycle,
            agent_name,
            Some("Format this: {{output}} (intent: {{intent}})"),
            "raw-final-output",
            None,
            Some(5),
            Some("summarize"),
            &tenant,
            None,
        )
        .await
        .expect("invoke_agent_handler should succeed");

        let inputs = capturing.captured_inputs();
        assert_eq!(inputs.len(), 1, "exactly one execution should be started");
        let captured = &inputs[0];

        let payload = captured
            .input
            .as_object()
            .expect("synthetic payload must be a JSON object, not a bare string");

        let captured_tenant = payload
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .expect("synthetic payload must include tenant_id (regression)");
        assert_eq!(
            captured_tenant,
            tenant.to_string(),
            "tenant_id in synthetic payload must match the tenant passed into invoke_agent_handler"
        );

        let workflow_input = payload
            .get("workflow_input")
            .and_then(|v| v.as_str())
            .expect("synthetic payload must include workflow_input carrying the rendered prompt");
        assert_eq!(
            workflow_input, "Format this: raw-final-output (intent: summarize)",
            "workflow_input must contain the Handlebars-rendered prompt text"
        );
    }

    /// AEGIS DEC-31 c3 (CLAUSE-474): a handler's `input_template` renders in
    /// strict mode, so a key it does not hold (`{{outptu}}`) hands the agent
    /// the error placeholder, not the template with a blank where the output
    /// should be, and not the raw output as if the template had rendered.
    #[tokio::test]
    async fn a_handler_template_with_a_missing_key_hands_the_agent_the_error_placeholder() {
        let agent_name = "test-formatter";
        let agent = test_agent(agent_name);
        let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
            agent,
            only_for: None,
        });
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");

        let capturing = Arc::new(CapturingExecutionService::new(tenant.clone()));
        let exec_svc: Arc<dyn ExecutionService> = capturing.clone();

        let _ = invoke_agent_handler(
            &exec_svc,
            &lifecycle,
            agent_name,
            Some("Format this: {{outptu}}"),
            "raw-final-output",
            None,
            Some(5),
            None,
            &tenant,
            None,
        )
        .await
        .expect("a strict failure answers the placeholder, not an error");

        let inputs = capturing.captured_inputs();
        assert_eq!(inputs.len(), 1, "exactly one execution should be started");
        let workflow_input = inputs[0]
            .input
            .as_object()
            .and_then(|p| p.get("workflow_input"))
            .and_then(|v| v.as_str())
            .expect("synthetic payload must include workflow_input");
        assert!(
            workflow_input.starts_with("{{ ERROR: ") && workflow_input.contains("outptu"),
            "a missing key must hand the agent the error placeholder, got: {workflow_input:?}"
        );
    }

    /// Regression: the local Handlebars instance in `invoke_agent_handler`
    /// must NOT HTML-escape the rendered template. The rendered string is
    /// fed to a downstream LLM agent as plain text, so backticks, double
    /// quotes, and angle brackets in `{{output}}` / `{{intent}}` must reach
    /// the agent verbatim. Previously, the Handlebars default escape function
    /// turned ``` ``` ``` into `&#x60;&#x60;&#x60;` and `"status"` into
    /// `&quot;status&quot;`, corrupting the formatter agent's input.
    #[tokio::test]
    async fn invoke_agent_handler_does_not_html_escape_rendered_template() {
        let agent_name = "test-formatter";
        let agent = test_agent(agent_name);
        let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
            agent,
            only_for: None,
        });
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");

        let capturing = Arc::new(CapturingExecutionService::new(tenant.clone()));
        let exec_svc: Arc<dyn ExecutionService> = capturing.clone();

        // Output containing every character that Handlebars' default
        // html_escape would mangle: backticks, double quotes, `<`, `>`, `&`.
        let raw_output = "```json\n{\"status\":\"ok\",\"x\":1,\"html\":\"<b>&amp;</b>\"}\n```";

        let _ = invoke_agent_handler(
            &exec_svc,
            &lifecycle,
            agent_name,
            Some("Render: {{output}} ({{intent}})"),
            raw_output,
            None,
            Some(5),
            Some("format & emit"),
            &tenant,
            None,
        )
        .await
        .expect("invoke_agent_handler should succeed");

        let inputs = capturing.captured_inputs();
        assert_eq!(inputs.len(), 1, "exactly one execution should be started");
        let captured = &inputs[0];

        let workflow_input = captured
            .input
            .as_object()
            .and_then(|p| p.get("workflow_input"))
            .and_then(|v| v.as_str())
            .expect("synthetic payload must include workflow_input");

        // Literal characters from the raw output must survive rendering.
        assert!(
            workflow_input.contains("```"),
            "rendered template must preserve raw backticks, got: {workflow_input}"
        );
        assert!(
            workflow_input.contains("\"status\""),
            "rendered template must preserve raw double quotes, got: {workflow_input}"
        );
        assert!(
            workflow_input.contains("<b>"),
            "rendered template must preserve raw angle brackets, got: {workflow_input}"
        );
        // Intent containing `&` must also survive verbatim.
        assert!(
            workflow_input.contains("format & emit"),
            "rendered template must preserve raw ampersand from intent, got: {workflow_input}"
        );

        // None of the HTML-entity escapes Handlebars would emit may appear,
        // unless they were literally in the input. (`&amp;` was in the raw
        // input, so it is allowed; the others were not.)
        assert!(
            !workflow_input.contains("&#x60;"),
            "backticks must not be HTML-escaped, got: {workflow_input}"
        );
        assert!(
            !workflow_input.contains("&quot;"),
            "double quotes must not be HTML-escaped, got: {workflow_input}"
        );
        assert!(
            !workflow_input.contains("&lt;"),
            "`<` must not be HTML-escaped, got: {workflow_input}"
        );
        assert!(
            !workflow_input.contains("&gt;"),
            "`>` must not be HTML-escaped, got: {workflow_input}"
        );
        // The intent's literal `&` must not be escaped to `&amp;`. The raw
        // output had a literal `&amp;` in it, so we count occurrences: the
        // input had exactly one `&amp;`, and the renderer must not introduce
        // additional `&amp;` sequences from the literal `&` in the intent.
        assert_eq!(
            workflow_input.matches("&amp;").count(),
            1,
            "no extra `&amp;` entities may be introduced by the renderer, got: {workflow_input}"
        );
    }

    /// A tenant's handler agent is found from its own tenant alone: from any
    /// other tenant it is "not found", by its name and by its id, and no
    /// execution starts.
    #[tokio::test]
    async fn another_tenants_output_handler_agent_is_not_found() {
        let owner = TenantId::from_string("u-owner-tenant-12345").expect("valid tenant");
        let caller = TenantId::from_string("u-caller-tenant-67890").expect("valid tenant");
        let agent = test_agent("owners-formatter");
        let by_id = agent.id.0.to_string();
        for name_or_id in ["owners-formatter".to_string(), by_id] {
            let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
                agent: agent.clone(),
                only_for: Some(owner.clone()),
            });
            let capturing = Arc::new(CapturingExecutionService::new(caller.clone()));
            let exec_svc: Arc<dyn ExecutionService> = capturing.clone();

            let error = invoke_agent_handler(
                &exec_svc,
                &lifecycle,
                &name_or_id,
                None,
                "raw-final-output",
                None,
                Some(5),
                None,
                &caller,
                Some(uuid::Uuid::new_v4()),
            )
            .await
            .expect_err("another tenant's handler agent must not be found");
            assert!(
                error.to_string().contains("not found"),
                "{name_or_id}: {error}"
            );
            assert!(
                capturing.captured_inputs().is_empty(),
                "{name_or_id}: an execution of another tenant's agent started"
            );
        }
    }

    // ── zaru ITEM-1473: the webhook's egress policy and header secrets ──
    //
    // ADR-103 D2 (CLAUSE-857): a webhook is POSTed only to a URL the
    // tenant's egress policy allows, refused at dispatch otherwise. That
    // policy is the declaring agent's manifest network policy, deny by
    // default (ADR-169 D1 rule 1; practice triage batch 0 §2.13). A header's
    // `${secret:PATH#FIELD}` is read from the run's workspace secrets at
    // delivery, only for a run its owner or an admin started (Q-52), and
    // never logged. Red first: on trunk none of these is checked, so each
    // webhook below fails only on DNS (`.test` resolves nowhere), and no
    // refusal names the policy or the secret.

    /// A service whose output handler's parent execution ran an agent
    /// admitting each of `allowlist` on 443 `tls` (`None`: no
    /// `spec.security`).
    fn webhook_service(
        allowlist: Option<Vec<&str>>,
    ) -> (StandardOutputHandlerService, TenantId, ExecutionId) {
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        let mut agent = test_agent("hook-declarer");
        agent.manifest.spec.security = allowlist.map(|hosts| {
            let egress: Vec<serde_json::Value> = hosts
                .iter()
                .map(|host| serde_json::json!({"host": host, "ports": [443], "protocol": "tls"}))
                .collect();
            serde_json::from_value(serde_json::json!({"network": {"egress": egress}})).unwrap()
        });
        let executions = Arc::new(CapturingExecutionService::new(tenant.clone()));
        *executions.agent_id.lock().unwrap() = Some(agent.id);
        let service = StandardOutputHandlerService::new(
            executions,
            Arc::new(OneAgentLifecycle {
                agent,
                only_for: None,
            }),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        );
        (service, tenant, ExecutionId::new())
    }

    fn webhook(url: &str, headers: &[(&str, &str)]) -> OutputHandlerConfig {
        OutputHandlerConfig::Webhook {
            url: url.to_string(),
            method: "POST".to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body_template: None,
            timeout_seconds: Some(2),
            retry: None,
            required: true,
        }
    }

    #[tokio::test]
    async fn a_webhook_to_a_host_its_agent_does_not_declare_is_refused_at_dispatch() {
        for (allowlist, parent) in [
            (Some(vec!["hooks.allowed.test"]), true),
            (Some(vec![]), true),
            (None, true),
            (Some(vec!["hooks.other.test"]), false),
        ] {
            let (service, tenant, exec) = webhook_service(allowlist.clone());
            let err = service
                .invoke(
                    &webhook("https://hooks.other.test/aegis", &[]),
                    "the output",
                    parent.then_some(&exec),
                    &tenant,
                    None,
                    None,
                )
                .await
                .expect_err("an undeclared webhook host must be refused");
            assert!(
                err.to_string().contains("spec.security.network"),
                "policy {allowlist:?}, parent {parent}: refused for another reason: {err}"
            );
        }
    }

    /// What stopped a handler is told only when it is the reader's to mend:
    /// any other error is a fault of the platform, told by a request id.
    #[test]
    fn a_failed_handler_tells_only_what_the_reader_can_mend() {
        let run = ExecutionId::new();
        let refused = refused!("Webhook host '{}' refused", "hooks.test");
        assert_eq!(
            OutputHandlerError::of(run, &refused).to_string(),
            "output handler failed: Webhook host 'hooks.test' refused"
        );
        let fault = anyhow!("error returned from database: pool-7f");
        let told = OutputHandlerError::of(run, &fault).to_string();
        assert!(told.contains("report request id "), "{told}");
        assert!(!told.contains("pool-7f"), "{told}");
    }

    /// A webhook is held to the whole rule, not to its host alone: the port
    /// and the protocol too. `any_public_host` names no host, so it admits
    /// no webhook.
    #[test]
    fn a_webhook_is_admitted_by_a_rule_naming_its_host_port_and_protocol() {
        let policy: crate::domain::network_policy::NetworkPolicy =
            serde_json::from_value(serde_json::json!({"egress": [
                {"host": "hooks.allowed.test", "ports": [443], "protocol": "tls"},
                {"host": "plain.allowed.test", "ports": [8080], "protocol": "http"},
                {"any_public_host": true, "ports": [443]}
            ]}))
            .unwrap();
        for url in [
            "https://hooks.allowed.test/aegis",
            "http://plain.allowed.test:8080/aegis",
        ] {
            assert!(webhook_host_allowed(url, &policy).is_ok(), "{url}");
        }
        for url in [
            "https://hooks.allowed.test:8443/aegis",
            "http://hooks.allowed.test:443/aegis",
            "https://plain.allowed.test:8080/aegis",
            "https://hooks.other.test/aegis",
        ] {
            assert!(webhook_host_allowed(url, &policy).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn a_host_the_agent_declares_passes_its_policy() {
        for (allowlist, url) in [
            (
                vec!["hooks.allowed.test"],
                "https://hooks.allowed.test/aegis",
            ),
            (vec!["*.allowed.test"], "https://a.allowed.test/aegis"),
            (
                vec!["HOOKS.Allowed.test"],
                "https://hooks.allowed.test/aegis",
            ),
        ] {
            let (service, tenant, exec) = webhook_service(Some(allowlist.clone()));
            let result = service
                .invoke(
                    &webhook(url, &[]),
                    "the output",
                    Some(&exec),
                    &tenant,
                    None,
                    None,
                )
                .await;
            if let Err(err) = result {
                assert!(
                    !err.to_string().contains("spec.security.network"),
                    "{url} under {allowlist:?} was refused by the policy: {err}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_header_secret_outside_an_owner_or_admin_run_is_never_sent() {
        let (service, tenant, exec) = webhook_service(Some(vec!["hooks.allowed.test"]));
        let err = service
            .invoke(
                &webhook(
                    "https://hooks.allowed.test/aegis",
                    &[("Authorization", "Bearer ${secret:hooks/aegis#token}")],
                ),
                "the output",
                Some(&exec),
                &tenant,
                None,
                None,
            )
            .await
            .expect_err("a header secret outside a run must be refused");
        assert!(
            err.to_string().contains("secret"),
            "the header's secret reference was not refused: {err}"
        );
    }

    struct NotProposed;

    #[async_trait]
    impl crate::domain::proposed_run::ProposedRuns for NotProposed {
        async fn vault_refusal(
            &self,
            _tenant: &TenantId,
            _run: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(None)
        }
    }

    struct Readers(Option<&'static str>);

    #[async_trait]
    impl crate::domain::workspace_secrets::SecretReaders for Readers {
        async fn read_refusal(
            &self,
            _team: &TenantId,
            _run: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(self.0)
        }
    }

    /// zaru ITEM-1473: a header's `${secret:PATH#FIELD}` is filled in from
    /// the run's own workspace; a team Member's run reads none (ITEM-40);
    /// a malformed reference is refused naming it, never a value.
    #[tokio::test]
    async fn a_header_secret_is_read_from_the_runs_workspace_and_only_by_its_owner_or_admin() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let person = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        for tenant in [&person, &team] {
            let at = crate::domain::workspace_secrets::SecretRef::parse("hooks/aegis#token")
                .unwrap()
                .location(tenant);
            store
                .write_secret(
                    &at.effective_mount(),
                    at.path(),
                    std::collections::HashMap::from([(
                        "token".to_string(),
                        SensitiveString::new("h00k-T0K3N"),
                    )]),
                    &AccessContext::system("test"),
                )
                .await
                .unwrap();
        }
        let headers = std::collections::HashMap::from([(
            "Authorization".to_string(),
            "Bearer ${secret:hooks/aegis#token}".to_string(),
        )]);
        let run = uuid::Uuid::new_v4();
        for (tenant, readers, expected) in [
            (&person, None, Ok("Bearer h00k-T0K3N")),
            (&team, None, Ok("Bearer h00k-T0K3N")),
            (
                &team,
                Some(crate::domain::workspace_secrets::MEMBER_RUN_READS_NO_TEAM_SECRET),
                Err(crate::domain::workspace_secrets::MEMBER_RUN_READS_NO_TEAM_SECRET),
            ),
        ] {
            let (service, _, _) = webhook_service(Some(vec!["hooks.allowed.test"]));
            let service = service.with_header_secrets(
                store.clone(),
                Arc::new(NotProposed),
                Arc::new(Readers(readers)),
            );
            let got = service
                .resolve_header_secrets(&headers, tenant, Some(run))
                .await;
            match expected {
                Ok(value) => assert_eq!(got.unwrap().0["Authorization"], value),
                Err(sentence) => {
                    let err = got
                        .expect_err("a member's run read a team secret")
                        .to_string();
                    assert_eq!(err, sentence);
                    assert!(!err.contains("h00k-T0K3N"));
                }
            }
        }
        let (service, tenant, _) = webhook_service(None);
        let service =
            service.with_header_secrets(store, Arc::new(NotProposed), Arc::new(Readers(None)));
        let bad =
            std::collections::HashMap::from([("X".to_string(), "${secret:../etc}".to_string())]);
        let err = service
            .resolve_header_secrets(&bad, &tenant, Some(run))
            .await
            .expect_err("a malformed reference must be refused");
        assert!(err.to_string().contains("PATH#FIELD"), "{err}");
        let plain = std::collections::HashMap::from([("X".to_string(), "plain".to_string())]);
        assert_eq!(
            service
                .resolve_header_secrets(&plain, &tenant, None)
                .await
                .unwrap()
                .0["X"],
            "plain"
        );
    }

    /// The start and the outcome of a workflow state's output handler are
    /// recorded on the workflow run the request names, whether the state had
    /// an agent execution of its own or none and whether the handler ran or
    /// failed, so the run's logs say what its handler did.
    #[tokio::test]
    async fn an_output_handlers_start_and_outcome_are_recorded_on_its_workflow_run() {
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        for (handler_agent, outcome) in
            [("test-formatter", "completed"), ("missing-agent", "failed")]
        {
            for parent in [None, Some(ExecutionId::new())] {
                let run = uuid::Uuid::new_v4();
                let event_bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(64));
                let mut events = event_bus.subscribe();
                let service = StandardOutputHandlerService::new(
                    Arc::new(CapturingExecutionService::new(tenant.clone())),
                    Arc::new(OneAgentLifecycle {
                        agent: test_agent("test-formatter"),
                        only_for: None,
                    }),
                    event_bus.clone(),
                );
                let config = OutputHandlerConfig::Agent {
                    agent_id: handler_agent.to_string(),
                    input_template: None,
                    timeout_seconds: Some(5),
                    required: false,
                };

                let _ = service
                    .invoke(
                        &config,
                        "raw-final-output",
                        parent.as_ref(),
                        &tenant,
                        None,
                        Some(run),
                    )
                    .await;

                let mut recorded = Vec::new();
                while let Ok(DomainEvent::Execution(event)) = events.try_recv() {
                    match event {
                        ExecutionEvent::OutputHandlerStarted { execution_id, .. } => {
                            recorded.push(("started", execution_id))
                        }
                        ExecutionEvent::OutputHandlerCompleted { execution_id, .. } => {
                            recorded.push(("completed", execution_id))
                        }
                        ExecutionEvent::OutputHandlerFailed { execution_id, .. } => {
                            recorded.push(("failed", execution_id))
                        }
                        _ => {}
                    }
                }
                assert_eq!(
                    recorded,
                    vec![("started", ExecutionId(run)), (outcome, ExecutionId(run))],
                    "{handler_agent}, parent {parent:?}"
                );
            }
        }
    }

    /// A handler's template is its author's text: it renders apart from the
    /// thread that serves the handler.
    #[tokio::test]
    async fn a_handlers_template_renders_apart_from_the_serving_thread() {
        use crate::infrastructure::template_rendering::rendered_on_this_thread;
        let before = rendered_on_this_thread();

        let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
            agent: test_agent("test-formatter"),
            only_for: None,
        });
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        let exec_svc: Arc<dyn ExecutionService> =
            Arc::new(CapturingExecutionService::new(tenant.clone()));
        invoke_agent_handler(
            &exec_svc,
            &lifecycle,
            "test-formatter",
            Some("Format this: {{output}}"),
            "the output",
            None,
            Some(5),
            None,
            &tenant,
            None,
        )
        .await
        .expect("the handler runs");
        assert_eq!(rendered_on_this_thread(), before, "an agent's input");

        let (service, tenant, parent) = webhook_service(Some(vec!["hooks.allowed.test"]));
        let mut config = webhook("https://hooks.allowed.test/aegis", &[]);
        if let OutputHandlerConfig::Webhook { body_template, .. } = &mut config {
            *body_template = Some("{{output}}".to_string());
        }
        service
            .invoke(&config, "the output", Some(&parent), &tenant, None, None)
            .await
            .expect_err("the name is nobody's");
        assert_eq!(rendered_on_this_thread(), before, "a webhook's body");
    }

    /// A handler whose template is not taken fails with the sentence: no agent
    /// is started and no address is looked up.
    #[tokio::test]
    async fn a_handlers_template_with_parts_fails_the_handler() {
        const PARTS: &str = "{{#*inline \"note\"}}a note{{/inline}}{{> note}}";

        let agent_name = "test-formatter";
        let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(OneAgentLifecycle {
            agent: test_agent(agent_name),
            only_for: None,
        });
        let tenant = TenantId::from_string("u-test-tenant-12345").expect("valid tenant");
        let capturing = Arc::new(CapturingExecutionService::new(tenant.clone()));
        let exec_svc: Arc<dyn ExecutionService> = capturing.clone();
        let err = invoke_agent_handler(
            &exec_svc,
            &lifecycle,
            agent_name,
            Some(PARTS),
            "the output",
            None,
            Some(5),
            None,
            &tenant,
            None,
        )
        .await
        .expect_err("a template with parts fails the handler");
        assert!(err.to_string().contains("parts"), "{err}");
        assert!(capturing.captured_inputs().is_empty());

        let err = invoke_webhook_handler(
            "http://127.0.0.1:9/hook",
            "POST",
            &std::collections::HashMap::new(),
            Some(PARTS),
            "the output",
            Some(2),
            &tenant,
        )
        .await
        .expect_err("a template with parts fails the handler");
        assert!(err.to_string().contains("parts"), "{err}");
    }
}

// ---------------------------------------------------------------------------
// Webhook destinations (ADR-103 D2; zaru ITEM-1473)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod webhook_destination_tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::IpAddr;

    #[test]
    fn internal_addresses_are_forbidden_and_public_ones_are_not() {
        for forbidden in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
        ] {
            let ip: IpAddr = forbidden.parse().unwrap();
            assert!(webhook_ip_is_forbidden(ip), "{forbidden} must be forbidden");
        }
        for allowed in ["8.8.8.8", "93.184.215.14", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!webhook_ip_is_forbidden(ip), "{allowed} must be allowed");
        }
    }

    #[tokio::test]
    async fn webhook_urls_naming_internal_hosts_or_other_schemes_are_refused() {
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://localhost:8080/hook",
            "http://[::1]/hook",
            "http://[::ffff:127.0.0.1]/hook",
            "http://10.89.0.2:8088/v1/executions",
            "file:///etc/passwd",
            "gopher://8.8.8.8/",
        ] {
            assert!(
                webhook_destination(url).await.is_err(),
                "{url} must be refused"
            );
        }
    }

    #[tokio::test]
    async fn a_webhook_to_loopback_is_refused_before_any_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());

        let result = invoke_webhook_handler(
            &url,
            "POST",
            &HashMap::new(),
            None,
            "the output",
            Some(2),
            &TenantId::consumer(),
        )
        .await;

        let err = result.expect_err("a webhook to a loopback address must be refused");
        assert!(err.to_string().contains("refused"), "{err}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "the orchestrator connected to the loopback webhook"
        );
    }

    /// ITEM-1473: a delivery to an allowed destination records the reply's
    /// status and returns no output, the reply's body never becoming the
    /// state's output. Loopback stands in for a public address here; the
    /// destination check is `webhook_destination`'s, tested above.
    #[tokio::test]
    async fn an_allowed_webhook_answers_its_status_and_never_its_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 15\r\nConnection: close\r\n\r\ninternal secret",
                )
                .await
                .unwrap();
        });
        let url =
            reqwest::Url::parse(&format!("http://hooks.example:{}/hook", addr.port())).unwrap();

        let status = deliver_webhook(
            url,
            "hooks.example",
            &[addr],
            "POST",
            &HashMap::new(),
            "the output".to_string(),
            Duration::from_secs(2),
        )
        .await
        .expect("a delivery to an allowed destination succeeds");

        assert_eq!(status, reqwest::StatusCode::CREATED);
        server.await.unwrap();
    }
}
