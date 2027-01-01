// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Validation Service
//!
//! This application service implements multi-agent validation patterns including
//! Judge agents, consensus strategies, and gradient-based evaluation for agent outputs.
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Orchestrate validation workflows with multiple judge agents
//! - **Integration:** Execution Service → Child Judge Executions → Consensus Calculation
//!
//! # Validation Patterns
//!
//! ## Multi-Judge Consensus (ADR-016, ADR-017)
//!
//! Execute multiple judge agents as **child executions** (isolated peer agents, not
//! direct LLM calls) in parallel and aggregate their verdicts using configurable
//! consensus strategies:
//!
//! - **Weighted Average**: Combine scores using judge-specific weights
//! - **Majority Vote**: Simple majority with optional threshold
//! - **Top-N**: Select best N judges and average their scores
//! - **Unanimous**: Require all judges to agree
//!
//! ## Gradient Evaluation
//!
//! Judge agents return a verdict read as a `GradientResult` with:
//! - Continuous score 0.0–1.0 (not binary pass/fail), the one required field
//! - Confidence score (0.0–1.0)
//! - Detailed reasoning
//!
//! The verdict is read by [`read_judge_verdict`], whose contract is on
//! [`GradientResult`]; an output it cannot read is a
//! [`crate::domain::validation::JudgeFault`] naming the judge, not a fault in
//! the worker's output. A judge whose verdict cannot be read is run once more
//! as a fresh child execution with the same input; each fault publishes
//! [`crate::domain::events::ValidationEvent::JudgeFault`], and a second fault is
//! returned as the error, a `JudgeFault` saying the judge faulted twice (ADR-017's
//! Update of 2026-10-01). The supervisor ends the execution on it rather than
//! handing it to the worker as feedback. A judge's `timeout_seconds` bounds its
//! run and its re-run together: the re-run is given the time the first run
//! left, and is not started when none is left (AEGIS ADR-141, Update of
//! 2026-10-16 `tries-end-names-their-cause-2026-10-16`, clause 11).
//!
//! # Example
//!
//! ```rust,ignore
//! # use aegis_orchestrator_core::application::validation::ValidationService;
//! # use aegis_orchestrator_core::domain::validation::ValidationRequest;
//! # use aegis_orchestrator_core::domain::agent::AgentId;
//! # use aegis_orchestrator_core::domain::execution::ExecutionId;
//! # use aegis_orchestrator_core::domain::workflow::ConsensusConfig;
//! # async fn example(service: &ValidationService) -> anyhow::Result<()> {
//! let execution_id = ExecutionId::new();
//! let agent_id = AgentId::new();
//! let judges = vec![(AgentId::new(), 1.0)];
//! let request = ValidationRequest::new();
//! let config = ConsensusConfig::default();
//!
//! let consensus = service.validate_with_judges(
//!     execution_id,
//!     agent_id,
//!     1,
//!     request,
//!     judges,
//!     Some(config),
//!     30,
//!     100,
//!     &tenant_id,
//!     &JudgeAttribution::workflow_step(None),
//! ).await?;
//! # Ok(())
//! # }
//! ```

use crate::application::agent::AgentLifecycleService;
use crate::application::dispatch_capability::as_judge;
use crate::application::execution::{ExecutionService, StandardExecutionService};
use crate::application::work_apart;
use crate::domain::agent::{AgentId, AgentManifest, ValidatorSpec};
use crate::domain::execution::{
    Execution, ExecutionError, ExecutionId, ExecutionInput, ExecutionStatus,
};
use crate::domain::goal::{
    judge_context_or_default, JudgeContext, JudgeContextSource, OverLimit,
    JUDGE_PROMPT_RESERVE_BYTES,
};
use crate::domain::repository::RepositoryError;
use crate::domain::runtime::platform_fault_of_a_run;
use crate::domain::shared_kernel::TenantId;
use crate::domain::validation::{
    extract_json_from_text, read_judge_verdict, GradientResult, GradientValidator, JudgeFault,
    MultiJudgeConsensus, OutputGradientValidator, SystemGradientValidator, ValidationContext,
    ValidationPipeline, ValidationRequest, ValidationStopped, ValidatorEntry, ValidatorKind,
};
use crate::domain::workflow::{ConfidenceWeighting, ConsensusConfig, ConsensusStrategy};
use anyhow::{anyhow, Result};
use std::sync::Arc;
use std::time::Duration;

/// The internal service a judge runs as when no person stands behind it
/// (AEGIS security-audits/015, C).
pub const JUDGE_SERVICE: &str = "aegis-judge";

/// Who a judge started as a top-level execution acts as (AEGIS
/// security-audits/015, C): never the operator. A child judge inherits its
/// parent's identity and is not affected.
#[derive(Debug, Clone)]
pub struct JudgeAttribution {
    /// The identity the judge is started by.
    pub caller: crate::domain::iam::UserIdentity,
    /// The workflow execution the judged state belongs to, recorded on the
    /// judge's input, so the judge acts for that workflow's starter.
    pub workflow_execution_id: Option<uuid::Uuid>,
}

impl JudgeAttribution {
    /// A workflow state's judges, which the worker asks for: started by the
    /// service identity [`JUDGE_SERVICE`] in `workflow_execution_id`, so each
    /// acts for the person who started that workflow, or for no person.
    pub fn workflow_step(workflow_execution_id: Option<uuid::Uuid>) -> Self {
        Self {
            caller: crate::domain::iam::UserIdentity::internal_service(
                crate::application::validation_service::JUDGE_SERVICE,
            ),
            workflow_execution_id,
        }
    }

    /// Judges a person's own call asks for, such as `aegis.workflow.create`
    /// from a chat session: started as that caller.
    pub fn caller(caller: crate::domain::iam::UserIdentity) -> Self {
        Self {
            caller,
            workflow_execution_id: None,
        }
    }
}

pub struct ValidationService {
    event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    execution_service: Arc<dyn ExecutionService>,
    agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
    /// Where each judge alias's room is read (AEGIS ADR-131 U19); `None`
    /// bounds every judge's prompt by [`JudgeContext::UNCONFIGURED`].
    judge_context: Option<Arc<dyn JudgeContextSource>>,
}

impl ValidationService {
    pub fn new(
        event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
        execution_service: Arc<dyn ExecutionService>,
        agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
    ) -> Self {
        Self {
            event_bus,
            execution_service,
            agent_lifecycle_service,
            judge_context: None,
        }
    }

    /// Read each judge alias's context and output allowance from `source`
    /// (U19): the daemon passes the node configuration's alias table.
    pub fn with_judge_context(mut self, source: Arc<dyn JudgeContextSource>) -> Self {
        self.judge_context = Some(source);
        self
    }

    /// The source each judge alias's room is read from, as the composition
    /// root gave it.
    pub fn judge_context(&self) -> Option<&Arc<dyn JudgeContextSource>> {
        self.judge_context.as_ref()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn validate_with_judges(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        iteration_number: u8,
        request: ValidationRequest,
        judges: Vec<(AgentId, f64)>, // (judge_id, weight)
        config: Option<ConsensusConfig>,
        timeout_seconds: u64,
        poll_interval_ms: u64,
        tenant_id: &TenantId,
        attribution: &JudgeAttribution,
    ) -> Result<MultiJudgeConsensus> {
        if judges.is_empty() {
            return Err(ValidationStopped("No judges provided for validation".to_string()).into());
        }

        let config = config.unwrap_or(ConsensusConfig {
            strategy: ConsensusStrategy::WeightedAverage,
            threshold: None,
            min_agreement_confidence: None,
            n: None,
            min_judges_required: 1,
            confidence_weighting: None,
        });

        // Validate confidence weighting if provided
        if let Some(ref weighting) = config.confidence_weighting {
            weighting
                .validate()
                .map_err(|e| ValidationStopped(format!("Invalid confidence weighting: {e}")))?;
        }

        let mut futures = Vec::new();
        for (judge_id, weight) in &judges {
            let service = self.execution_service.clone();
            let lifecycle = self.agent_lifecycle_service.clone();
            let req = request.clone();
            let judge = *judge_id;
            let w = *weight;
            let timeout = timeout_seconds;
            let poll_interval = poll_interval_ms;
            let parent_id = execution_id;
            let tenant = tenant_id.clone();
            let event_bus = self.event_bus.clone();
            let judge_context = self.judge_context.clone();
            let attribution = attribution.clone();

            futures.push(tokio::spawn(async move {
                match Self::run_judge(
                    service,
                    lifecycle,
                    judge,
                    req,
                    parent_id,
                    tenant,
                    timeout,
                    poll_interval,
                    event_bus,
                    judge_context,
                    attribution,
                )
                .await
                {
                    Ok((_agent_id, gradient_result)) => Ok((judge, gradient_result, w)),
                    Err(e) => Err(e),
                }
            }));
        }

        let mut results = Vec::new();
        let mut first_fault: Option<JudgeFault> = None;
        let mut failures: Vec<String> = Vec::new();
        for future in futures {
            match future.await {
                Ok(Ok((agent_id, result, weight))) => {
                    // Publish individual judge result
                    self.event_bus.publish_execution_event(
                        crate::domain::events::ExecutionEvent::Validation(
                            crate::domain::events::ValidationEvent::GradientValidationPerformed {
                                execution_id,
                                agent_id,
                                iteration_number,
                                score: result.score,
                                confidence: result.confidence,
                                validated_at: chrono::Utc::now(),
                            },
                        ),
                    );
                    results.push((agent_id, result, weight));
                }
                Ok(Err(e)) => {
                    tracing::warn!("Judge execution failed: {}", e);
                    keep_first_judge_fault(&mut first_fault, &e);
                    failures.push(judge_failure_of(execution_id, &e));
                }
                Err(e) => tracing::error!("Join error: {}", e),
            }
        }

        // Check minimum judges requirement
        if results.len() < config.min_judges_required {
            return Err(insufficient_judges_error(
                judges_shortfall(
                    "Insufficient judges succeeded",
                    results.len(),
                    config.min_judges_required,
                    judges.len(),
                    &failures,
                ),
                first_fault,
            ));
        }

        let consensus = self.compute_consensus(results, &config)?;

        // Publish consensus event
        self.event_bus
            .publish_execution_event(crate::domain::events::ExecutionEvent::Validation(
                crate::domain::events::ValidationEvent::MultiJudgeConsensus {
                    execution_id,
                    agent_id,
                    judge_scores: consensus
                        .individual_results
                        .iter()
                        .map(|(id, r)| (*id, r.score))
                        .collect(),
                    final_score: consensus.final_score,
                    confidence: consensus.consensus_confidence,
                    reached_at: chrono::Utc::now(),
                },
            ));

        Ok(consensus)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_judge(
        service: Arc<dyn ExecutionService>,
        lifecycle: Arc<dyn AgentLifecycleService>,
        judge_id: AgentId,
        request: ValidationRequest,
        parent_execution_id: ExecutionId,
        tenant_id: TenantId,
        timeout_seconds: u64,
        poll_interval_ms: u64,
        event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
        judge_context: Option<Arc<dyn JudgeContextSource>>,
        attribution: JudgeAttribution,
    ) -> Result<(AgentId, GradientResult)> {
        // Fetch the judge agent manifest to read its declared input_schema,
        // among the agents the caller's tenant sees: its own, then the
        // system tenant's. Read in the system tenant alone, a judge of the
        // caller's own workspace was never found.
        let judge_agent = lifecycle.get_agent_visible(&tenant_id, judge_id).await?;
        let judge_name = judge_agent.manifest.metadata.name.clone();

        // Build the execution input by mapping ValidationRequest fields to the judge's
        // declared spec.input_schema properties.  The mapping is canonical across all
        // four built-in judge agents; any property not covered falls back to
        // request.context[property_name] if present.
        let (intent, input) = judge_start_input(
            judge_agent.manifest.spec.input_schema.as_ref(),
            &request,
            &judge_name,
        );
        let input = ExecutionInput {
            intent,
            input,
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: attribution.workflow_execution_id,
            attachments: Vec::new(),
        };

        // Spawn as a child execution (ADR-016: judges are isolated peer agents),
        // once more on an unreadable verdict (ADR-017's Update of 2026-10-01).
        let result = run_judge_with_one_rerun(JudgeRun {
            service: service.as_ref(),
            tenant_id: &tenant_id,
            judge_id,
            judge_name: &judge_name,
            input,
            bound: JudgeBound::of(judge_context.as_deref(), &judge_agent.manifest),
            parent_execution_id,
            caller: &attribution.caller,
            timeout_seconds,
            poll_interval_ms,
            event_bus: Some(event_bus.as_ref()),
        })
        .await?;
        Ok((judge_id, result))
    }

    fn compute_consensus(
        &self,
        results: Vec<(AgentId, GradientResult, f64)>,
        config: &ConsensusConfig,
    ) -> Result<MultiJudgeConsensus> {
        compute_consensus_for_strategy(results, config)
    }
}

/// The intent and the input a judge is started with. A judge that declares a
/// `spec.input_schema` gets one entry for each of its properties
/// ([`judge_input_payload`]) and no intent; one that declares none gets the
/// criteria as its intent and the content as plain text (ADR-092 D10).
pub(crate) fn judge_start_input(
    input_schema: Option<&serde_json::Value>,
    request: &ValidationRequest,
    judge_name: &str,
) -> (Option<String>, serde_json::Value) {
    let Some(schema) = input_schema else {
        return (
            Some(request.criteria.clone()),
            serde_json::Value::String(request.content.clone()),
        );
    };
    let properties = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .cloned()
        .unwrap_or_default();
    let payload = judge_input_payload(&properties, request, judge_name);
    (None, serde_json::Value::Object(payload))
}

/// The input a judge run by [`ValidationService::validate_with_judges`] is
/// started with: one entry for each property of the judge's declared
/// `spec.input_schema`. The content judged, the criteria and the judge's own
/// name fill their properties; every other property is read from the
/// request's context by its name, and is left out, never sent as null, when
/// the context has none.
pub(crate) fn judge_input_payload(
    properties: &serde_json::Map<String, serde_json::Value>,
    request: &ValidationRequest,
    judge_name: &str,
) -> serde_json::Map<String, serde_json::Value> {
    // What the content's author was asked for, where the request says it. A
    // request that names none sends its task as the criteria, as a workflow's
    // validator state does.
    let authors_task = request
        .context
        .as_ref()
        .and_then(|c| c.get(AUTHORS_TASK))
        .and_then(|task| task.as_str())
        .unwrap_or(request.criteria.as_str());
    let mut payload = serde_json::Map::new();
    for prop_name in properties.keys() {
        let value: serde_json::Value = match prop_name.as_str() {
            // content → primary output being evaluated
            "generated_manifest" | "output" | "generated_workflow" => {
                serde_json::Value::String(request.content.clone())
            }
            // criteria → what the content is scored for
            "criteria" => serde_json::Value::String(request.criteria.clone()),
            // the task → what the content's author was asked for
            "user_objective" | "task" => serde_json::Value::String(authors_task.to_string()),
            // validation_context is always the judge's own name
            "validation_context" => serde_json::Value::String(judge_name.to_string()),
            // every other property: the request's context, by its name, and
            // left out when the context has none. A null would be refused
            // against the judge's schema at a top-level start (ADR-092 D7).
            other => match request
                .context
                .as_ref()
                .and_then(|c| c.get(other))
                .filter(|v| !v.is_null())
            {
                Some(value) => value.clone(),
                None => continue,
            },
        };
        payload.insert(prop_name.clone(), value);
    }
    payload
}

/// The key of a [`ValidationRequest`]'s context under which it says what the
/// author of its content was asked for. A judge's `task` or `user_objective`
/// is that, never the judge's own work: a judge handed "evaluate this
/// manifest" as the task scores a manifest as a failure to evaluate one.
pub(crate) const AUTHORS_TASK: &str = "authors_task";

/// What the judges of `aegis.workflow.create` score a manifest for.
pub(crate) const WORKFLOW_MANIFEST_CRITERIA: &str = "Score the workflow manifest in the output for correctness, transition safety, DDD alignment, and production readiness. Its author was asked to write that manifest, not to evaluate one. A state that names `needs` is entered by no transition: it starts once every state it needs has ended, so a state with no transitions is no dead end when another state needs it. Thresholded validator states must use explicit score-based routing: require `score_below` for low-score outcomes, and reject any state that mixes `on_success` with `score_*` transitions.";

/// The request the judges of `aegis.workflow.create` are started from:
/// `manifest_yaml` to score, what they score it for and, apart from that,
/// what its author was asked for, with `task_context` when the create gave
/// one. `context` is the create's own, an object.
pub(crate) fn workflow_manifest_judging(
    manifest_yaml: &str,
    task_context: &str,
    mut context: serde_json::Value,
) -> ValidationRequest {
    let authors_task = if task_context.trim().is_empty() {
        "Write an AEGIS workflow manifest.".to_string()
    } else {
        format!("Write an AEGIS workflow manifest for this request:\n{task_context}")
    };
    context[AUTHORS_TASK] = serde_json::Value::String(authors_task);
    ValidationRequest {
        content: manifest_yaml.to_string(),
        criteria: WORKFLOW_MANIFEST_CRITERIA.to_string(),
        context: Some(context),
    }
}

/// The key of a verdict's metadata under which it names the execution of the
/// judge that gave it.
pub(crate) const JUDGE_EXECUTION_ID: &str = "judge_execution_id";

/// `verdict`, naming the judge's execution that gave it, so that whoever
/// reads a refusal can open the judge's own run.
fn named_by_its_execution(mut verdict: GradientResult, execution: ExecutionId) -> GradientResult {
    verdict.metadata.insert(
        JUDGE_EXECUTION_ID.to_string(),
        serde_json::Value::String(execution.to_string()),
    );
    verdict
}

/// Each judge's own verdict of `consensus`, for an answer that refuses on
/// it: the judge, its score and confidence, its reasoning and signals, and
/// its execution. A score alone tells nobody what to change.
pub(crate) fn judges_own_verdicts(consensus: &MultiJudgeConsensus) -> serde_json::Value {
    consensus
        .individual_results
        .iter()
        .map(|(judge, verdict)| {
            serde_json::json!({
                "judge_agent_id": judge.0.to_string(),
                "score": verdict.score,
                "confidence": verdict.confidence,
                "reasoning": verdict.reasoning,
                "signals": verdict.signals,
                "execution_id": verdict.metadata.get(JUDGE_EXECUTION_ID),
            })
        })
        .collect()
}

/// `input` with each of `fields` that the judge's `input_schema` names among
/// its properties. A field it does not name is left out: each is sent whole,
/// `stderr` at any length, and an input larger than the judge's model holds
/// runs no judge, so a judge that did not ask is not put past its limit.
fn with_fields_the_judge_names<const N: usize>(
    mut input: serde_json::Value,
    input_schema: Option<&serde_json::Value>,
    fields: [(&str, serde_json::Value); N],
) -> serde_json::Value {
    let named = input_schema
        .and_then(|schema| schema.get("properties"))
        .and_then(|properties| properties.as_object());
    if let Some(named) = named {
        for (field, value) in fields {
            if named.contains_key(field) {
                input[field] = value;
            }
        }
    }
    input
}

/// The tools refused to the judged try: those `ctx` carries, then those on
/// record on the current try of `execution_id`, each once.
async fn policy_violations_of(
    ctx: &ValidationContext,
    service: &dyn ExecutionService,
    tenant_id: &TenantId,
    execution_id: ExecutionId,
) -> Vec<String> {
    let mut violations = ctx.policy_violations.clone();
    let judged = service
        .get_execution_for_tenant(tenant_id, execution_id)
        .await
        .ok();
    if let Some(current) = judged.as_ref().and_then(|e| e.current_iteration()) {
        for tool in &current.policy_violations {
            if !violations.contains(tool) {
                violations.push(tool.clone());
            }
        }
    }
    violations
}

/// The input [`SemanticAgentValidator`] starts its judge with, a judge that
/// declares `input_schema`. The try's `exit_code` and `stderr` are in it when
/// that schema names them.
pub(crate) fn semantic_judge_input(
    ctx: &ValidationContext,
    criteria: &str,
    generation_evidence: Option<serde_json::Value>,
    tool_audit_history: &[crate::domain::execution::TrajectoryStep],
    policy_violations: &[String],
    input_schema: Option<&serde_json::Value>,
) -> serde_json::Value {
    // Parse ctx.output as JSON so the judge receives a proper JSON value
    // rather than a double-encoded string when the agent emits valid JSON.
    let output_value: serde_json::Value = serde_json::from_str(&ctx.output)
        .unwrap_or_else(|_| serde_json::Value::String(ctx.output.clone()));
    let mut input = serde_json::json!({
        "task": ctx.task,
        "output": output_value,
        "program_checks": program_checks_of(tool_audit_history),
        "tool_audit_history": tool_audit_history,
        "worker_mounts": ctx.worker_mounts.clone(),
        "criteria": criteria,
        "policy_violations": policy_violations,
        "validation_context": "semantic_judge"
    });
    // Absent evidence is left out, never sent as null.
    if let Some(evidence) = generation_evidence.filter(|v| !v.is_null()) {
        input["generation_evidence"] = evidence;
    }
    with_fields_the_judge_names(
        input,
        input_schema,
        [
            ("exit_code", serde_json::json!(ctx.exit_code)),
            ("stderr", serde_json::json!(ctx.stderr)),
        ],
    )
}

/// The input [`MultiJudgeAgentValidator`] starts one of its judges with, a
/// judge that declares `input_schema`. The try's `exit_code`, `stderr` and
/// `policy_violations` are in it when that schema names them.
pub(crate) fn multi_judge_input(
    ctx: &ValidationContext,
    criteria: &str,
    policy_violations: &[String],
    input_schema: Option<&serde_json::Value>,
) -> serde_json::Value {
    with_fields_the_judge_names(
        serde_json::json!({
            "task": ctx.task,
            "output": ctx.output,
            "worker_mounts": ctx.worker_mounts.clone(),
            "criteria": criteria,
            "validation_context": "multi_judge"
        }),
        input_schema,
        [
            ("exit_code", serde_json::json!(ctx.exit_code)),
            ("stderr", serde_json::json!(ctx.stderr)),
            ("policy_violations", serde_json::json!(policy_violations)),
        ],
    )
}

/// The counter of judge starts refused, by judge.
pub const JUDGE_START_FAILURES_METRIC: &str = "aegis_judge_start_failures_total";

/// A judge that could not be started: logged at ERROR and counted by judge,
/// so a refused start is seen at once, and answered naming the judge and what
/// the start says of itself, which the caller's failure carries. `parent` is
/// the execution it was to judge.
fn judge_could_not_start(
    judge_name: &str,
    parent: ExecutionId,
    error: anyhow::Error,
) -> anyhow::Error {
    let reason = format!("{error:#}");
    tracing::error!(
        judge_agent = %judge_name,
        error = %reason,
        "a judge could not start"
    );
    metrics::counter!(JUDGE_START_FAILURES_METRIC, "judge" => judge_name.to_string()).increment(1);
    let told = StandardExecutionService::own_sentence(&error)
        .unwrap_or_else(|| platform_fault_of_a_run(parent, &reason));
    ValidationStopped(format!("judge {judge_name} could not start: {told}")).into()
}

/// Too few judges gave a verdict: how many did, of how many, then each
/// judge's own failure. A judge fault is not repeated here: the shortfall
/// carries it beneath itself.
fn judges_shortfall(
    prefix: &str,
    succeeded: usize,
    required: usize,
    total: usize,
    failures: &[String],
) -> String {
    let count = format!("{prefix}: {succeeded} of {required} required (total: {total})");
    let named: Vec<&str> = failures
        .iter()
        .map(String::as_str)
        .filter(|f| !f.is_empty())
        .collect();
    if named.is_empty() {
        count
    } else {
        format!("{count}: {}", named.join("; "))
    }
}

/// The wait between two reads of a judge's execution; zero is refused.
fn judge_poll_interval(poll_interval_ms: u64) -> Result<Duration> {
    if poll_interval_ms == 0 {
        return Err(
            ValidationStopped("poll_interval_ms must be greater than 0".to_string()).into(),
        );
    }
    Ok(Duration::from_millis(poll_interval_ms))
}

/// A judge's time as its timed-out sentence states it: whole seconds when it
/// is whole, otherwise seconds to the millisecond with no trailing zero.
fn judge_seconds(time: Duration) -> String {
    let millis = time.as_millis();
    if millis.is_multiple_of(1000) {
        format!("{}", millis / 1000)
    } else {
        format!("{}.{:03}", millis / 1000, millis % 1000)
            .trim_end_matches('0')
            .to_string()
    }
}

// ── Running a judge (ADR-016) and its one re-run on a fault (ADR-017) ─────────

/// One judge to run as a child execution of the execution it validates.
struct JudgeRun<'a> {
    service: &'a dyn ExecutionService,
    tenant_id: &'a TenantId,
    judge_id: AgentId,
    judge_name: &'a str,
    input: ExecutionInput,
    /// The prompt the judge's model holds (U19).
    bound: JudgeBound,
    parent_execution_id: ExecutionId,
    /// Who the judge is started as when it starts top-level (AEGIS
    /// security-audits/015, C).
    caller: &'a crate::domain::iam::UserIdentity,
    /// Bounds the judge's run and its one re-run together: the re-run is
    /// given what the first run left of it.
    timeout_seconds: u64,
    poll_interval_ms: u64,
    /// Where each [`JudgeFault`] is published; `None` publishes nothing.
    event_bus: Option<&'a crate::infrastructure::event_bus::EventBus>,
}

/// The room a validation judge's prompt has (AEGIS ADR-131 U19, by U16a's
/// measure): its alias's `context_window - max_output_tokens` from the alias
/// table, in UTF-8 bytes, and beside the input the judge's own instruction
/// and prompt template measured from its manifest, plus
/// [`JUDGE_PROMPT_RESERVE_BYTES`] for the chat template, the tool
/// definitions and the system's framing around them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JudgeBound {
    context: JudgeContext,
    reserve_bytes: usize,
}

impl JudgeBound {
    fn of(source: Option<&dyn JudgeContextSource>, manifest: &AgentManifest) -> Self {
        let task = manifest.spec.task.as_ref();
        let own_bytes = task
            .and_then(|t| t.instruction.as_deref())
            .map_or(0, str::len)
            + task
                .and_then(|t| t.prompt_template.as_deref())
                .map_or(0, str::len);
        Self {
            context: judge_context_or_default(source, &manifest.spec.runtime.model),
            reserve_bytes: own_bytes + JUDGE_PROMPT_RESERVE_BYTES,
        }
    }

    /// `None` when the judge's prompt with `input` fits its model; otherwise
    /// the sizes. The input is measured as `{{input}}` renders it, compact
    /// JSON, with the intent beside it when one is given.
    fn over_limit(&self, input: &ExecutionInput) -> Option<OverLimit> {
        let mut text = serde_json::to_string(&input.input).unwrap_or_default();
        if let Some(intent) = &input.intent {
            text.push_str(intent);
        }
        OverLimit::check(&text, self.reserve_bytes, self.context)
    }
}

/// The largest part of a judge's input as a person is told of it, and its
/// bytes in the JSON the judge is given: a field by its name, or the whole of
/// an input that has no fields, or the criteria it is given beside.
fn largest_part(input: &ExecutionInput) -> Option<(String, usize)> {
    let bytes = |value: &serde_json::Value| {
        serde_json::to_string(value)
            .map(|text| text.len())
            .unwrap_or_default()
    };
    let mut parts: Vec<(String, usize)> = match &input.input {
        serde_json::Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (format!("`{name}`"), bytes(value)))
            .collect(),
        whole => vec![("the content to judge".to_string(), bytes(whole))],
    };
    if let Some(criteria) = &input.intent {
        parts.push(("the criteria".to_string(), criteria.len()));
    }
    // `generation_evidence` is read out of `output` and can be as large; the
    // output is then the one to name.
    parts
        .into_iter()
        .max_by_key(|(name, bytes)| (*bytes, name == "`output`"))
}

/// The security context a judge started as a top-level execution runs under:
/// the one the tool surface starts a chat session's other executions under
/// (`aegis.agent.generate`), unless the judge's manifest names its own.
const TOP_LEVEL_JUDGE_SECURITY_CONTEXT: &str = "aegis-system-agent-runtime";

/// Start the judge as a fresh execution with `input`, wait for it up to
/// `budget` from this call, and read its last output as a verdict. The outer
/// error is the run itself failing (start, poll, the budget spent, the judge
/// failed or cancelled), the timed-out sentence naming `budget`; the inner is
/// a verdict that cannot be read.
///
/// The judge is a child of the execution it validates when that execution is
/// stored. When it is stored nowhere, as a Zaru chat session's execution id
/// minted at attestation is not, no child can be started of it, and the judge
/// is started instead as a top-level execution in the caller's tenant (see
/// [`start_judge`]).
async fn run_judge_once(
    run: &JudgeRun<'_>,
    input: ExecutionInput,
    budget: Duration,
) -> Result<std::result::Result<GradientResult, JudgeFault>> {
    let poll_interval = judge_poll_interval(run.poll_interval_ms)?;
    let now = tokio::time::Instant::now();
    // A budget past what the clock can hold waits as long as a year does.
    let deadline = now
        .checked_add(budget)
        .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60));
    let exec_id = start_judge(run, input).await?;

    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(ValidationStopped(format!(
                "Judge '{}' timed out after {} seconds",
                run.judge_name,
                judge_seconds(budget)
            ))
            .into());
        }
        let exec = run
            .service
            .get_execution_for_tenant(run.tenant_id, exec_id)
            .await?;
        match exec.status {
            ExecutionStatus::Completed => {
                let last_iter = exec
                    .iterations()
                    .last()
                    .ok_or_else(|| anyhow!("Judge completed but has no iterations"))?;
                let output_str = last_iter.output.as_deref().unwrap_or_default();
                let verdict = read_judge_verdict(run.judge_name, output_str);
                return Ok(verdict.map(|verdict| named_by_its_execution(verdict, exec_id)));
            }
            ExecutionStatus::Failed | ExecutionStatus::Cancelled => {
                return Err(ValidationStopped(judge_ended_error(run.judge_name, &exec)).into());
            }
            _ => {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::sleep(poll_interval.min(left)).await;
            }
        }
    }
}

/// The sentence for a judge execution that ended `Failed` or `Cancelled`: its
/// status and its own error verbatim after the judge's name, then the judge's
/// execution id, so the failure text of the run it judged names the judge's
/// cause. The error is the execution's `error`, or else its last iteration's.
fn judge_ended_error(judge_name: &str, exec: &Execution) -> String {
    let error = exec
        .error
        .as_deref()
        .or_else(|| {
            exec.iterations()
                .last()
                .and_then(|iteration| iteration.error.as_ref())
                .map(|error| error.message.as_str())
        })
        .map(str::trim)
        .filter(|error| !error.is_empty());
    let id = exec.id;
    match (&exec.status, error) {
        (ExecutionStatus::Cancelled, None) => {
            format!("Judge '{judge_name}' was cancelled (judge execution {id})")
        }
        (ExecutionStatus::Cancelled, Some(error)) => {
            format!("Judge '{judge_name}' was cancelled: {error} (judge execution {id})")
        }
        (_, Some(error)) => format!("Judge '{judge_name}' failed: {error} (judge execution {id})"),
        (_, None) => format!("Judge '{judge_name}' failed (judge execution {id})"),
    }
}

/// Start the judge as a child of `run.parent_execution_id`. A child takes its
/// parent's tenant, context and person, so a stored parent of another tenant
/// than `run.tenant_id` is refused before anything starts (ITEM-443). When
/// the child is refused and the parent is stored nowhere, start the judge
/// instead as a top-level execution in `run.tenant_id` under
/// [`TOP_LEVEL_JUDGE_SECURITY_CONTEXT`], as `run.caller`, with the same input
/// and the tenant written onto it. A refused child of a stored parent stays
/// refused, with the child start's own error.
async fn start_judge(run: &JudgeRun<'_>, input: ExecutionInput) -> Result<ExecutionId> {
    let parent_tenant = stored_tenant_of(run.service, run.parent_execution_id).await?;
    if parent_tenant
        .as_ref()
        .is_some_and(|tenant| tenant != run.tenant_id)
    {
        return Err(judge_could_not_start(
            run.judge_name,
            run.parent_execution_id,
            ExecutionError::Refused(format!(
                "the judged execution {} is not one of this tenant",
                run.parent_execution_id
            ))
            .into(),
        ));
    }
    let child_refused = match as_judge(run.service.start_child_execution(
        run.judge_id,
        input.clone(),
        run.parent_execution_id,
    ))
    .await
    {
        Ok(exec_id) => return Ok(exec_id),
        Err(e) => e,
    };
    if parent_tenant.is_some() {
        return Err(judge_could_not_start(
            run.judge_name,
            run.parent_execution_id,
            child_refused,
        ));
    }
    tracing::info!(
        judge_agent = %run.judge_name,
        parent_execution_id = %run.parent_execution_id,
        tenant_id = %run.tenant_id.as_str(),
        "Judge's parent execution is stored nowhere — starting the judge as a top-level execution"
    );
    as_judge(run.service.start_execution(
        run.judge_id,
        in_tenant(input, run.tenant_id),
        TOP_LEVEL_JUDGE_SECURITY_CONTEXT.to_string(),
        Some(run.caller),
    ))
    .await
    .map_err(|e| judge_could_not_start(run.judge_name, run.parent_execution_id, e))
}

/// The tenant of the stored execution `id`, or `None` when it is stored
/// nowhere. The unscoped lookup answers a missing execution with an error that
/// carries no repository error, or a repository `NotFound`; any other
/// repository error is the lookup failing, and is returned.
async fn stored_tenant_of(
    service: &dyn ExecutionService,
    id: ExecutionId,
) -> Result<Option<TenantId>> {
    match service.get_execution_unscoped(id).await {
        Ok(execution) => Ok(Some(execution.tenant_id)),
        Err(e) => match e
            .chain()
            .find_map(|cause| cause.downcast_ref::<RepositoryError>())
        {
            None | Some(RepositoryError::NotFound(_)) => Ok(None),
            Some(_) => Err(e.context(format!("reading the judge's parent execution {id}"))),
        },
    }
}

/// `input` carrying `tenant_id`, as every top-level execution must: written
/// onto an object input, and a plain input wrapped as `{ "input": <it> }`,
/// as the tool surface wraps a plain dispatch input.
fn in_tenant(mut input: ExecutionInput, tenant_id: &TenantId) -> ExecutionInput {
    let tenant = serde_json::Value::String(tenant_id.as_str().to_string());
    match &mut input.input {
        serde_json::Value::Object(map) => {
            map.insert("tenant_id".to_string(), tenant);
        }
        other => {
            let plain = std::mem::take(other);
            input.input = serde_json::json!({ "input": plain, "tenant_id": tenant });
        }
    }
    input
}

/// Run a judge; when its verdict cannot be read, run it once more as a fresh
/// child execution with the same input (ADR-017's Update of 2026-10-01). Every
/// fault publishes [`crate::domain::events::ValidationEvent::JudgeFault`]. A
/// second fault is returned as the error: a [`JudgeFault`] naming the judge and
/// saying it faulted twice, which the supervisor ends the execution on.
///
/// The judge's `timeout_seconds` bounds both runs together, its clock started
/// before the first (AEGIS ADR-141, Update of 2026-10-16
/// `tries-end-names-their-cause-2026-10-16`, clause 11): the re-run is given
/// what the first run left, to the millisecond, and its timed-out sentence
/// names that time. With nothing left the re-run is not started, and the
/// first fault is returned, its reason saying no time was left for a re-run.
///
/// A prompt the judge's model cannot hold is never sent and never cut (U19):
/// no judge runs, and the error is a [`JudgeFault`] whose reason is the sizes
/// in a sentence and the largest part of the input, which ends the iteration's
/// validation with that reason.
async fn run_judge_with_one_rerun(run: JudgeRun<'_>) -> Result<GradientResult> {
    if let Some(over) = run.bound.over_limit(&run.input) {
        let mut reason = over.sentence();
        if let Some((part, bytes)) = largest_part(&run.input) {
            reason.push_str(&format!(" Its largest part is {part}, {bytes} bytes."));
        }
        let fault = JudgeFault {
            judge_agent: run.judge_name.to_string(),
            ran: false,
            reason,
            output: String::new(),
        };
        publish_judge_fault(&run, &fault);
        tracing::warn!(
            judge_agent = %run.judge_name,
            size_chars = over.size_chars,
            size_bytes = over.size_bytes,
            limit_bytes = over.limit_bytes,
            "Judge input larger than its model holds — no judge runs"
        );
        return Err(anyhow::Error::new(fault));
    }
    let timeout = Duration::from_secs(run.timeout_seconds);
    let clock = tokio::time::Instant::now();
    let first = match run_judge_once(&run, run.input.clone(), timeout).await? {
        Ok(verdict) => return Ok(verdict),
        Err(fault) => fault,
    };
    publish_judge_fault(&run, &first);
    let left = timeout.saturating_sub(clock.elapsed());
    let left = Duration::from_millis(u64::try_from(left.as_millis()).unwrap_or(u64::MAX));
    if left.is_zero() {
        tracing::warn!(
            judge_agent = %first.judge_agent,
            reason = %first.reason,
            timeout_seconds = run.timeout_seconds,
            "Judge verdict cannot be read and its timeout is spent — no re-run"
        );
        return Err(anyhow::Error::new(JudgeFault {
            reason: format!(
                "{}; no time was left of its {} s for a re-run",
                first.reason, run.timeout_seconds
            ),
            judge_agent: first.judge_agent,
            ran: true,
            output: first.output,
        }));
    }
    tracing::warn!(
        judge_agent = %first.judge_agent,
        reason = %first.reason,
        "Judge verdict cannot be read — running the judge once more"
    );

    match run_judge_once(&run, run.input.clone(), left).await? {
        Ok(verdict) => Ok(verdict),
        Err(second) => {
            publish_judge_fault(&run, &second);
            Err(anyhow::Error::new(JudgeFault {
                reason: format!(
                    "it faulted twice, on two fresh runs; the first: {}; the second: {}",
                    first.reason, second.reason
                ),
                judge_agent: second.judge_agent,
                ran: true,
                output: second.output,
            }))
        }
    }
}

fn publish_judge_fault(run: &JudgeRun<'_>, fault: &JudgeFault) {
    if let Some(event_bus) = run.event_bus {
        // The event has no other word for a judge that was not run.
        let reason = if fault.ran {
            fault.reason.clone()
        } else {
            format!("no judge ran: {}", fault.reason)
        };
        event_bus.publish_execution_event(crate::domain::events::ExecutionEvent::Validation(
            crate::domain::events::ValidationEvent::JudgeFault {
                execution_id: run.parent_execution_id,
                judge_agent: fault.judge_agent.clone(),
                reason,
                judge_output: fault.output.clone(),
                faulted_at: chrono::Utc::now(),
            },
        ));
    }
}

/// Keep the first [`JudgeFault`] among the judges that failed, so a shortfall
/// of judges that faulted is reported as the judge fault it is.
fn keep_first_judge_fault(first_fault: &mut Option<JudgeFault>, error: &anyhow::Error) {
    if first_fault.is_none() {
        *first_fault = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<JudgeFault>())
            .cloned();
    }
}

/// A judge's failure as the shortfall names it; a [`JudgeFault`] is not
/// named here, because the shortfall carries it beneath itself. A failure with
/// no sentence of its own is a fault of the platform.
fn judge_failure_of(execution_id: ExecutionId, error: &anyhow::Error) -> String {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<JudgeFault>().is_some())
    {
        return String::new();
    }
    match ValidationStopped::of(error) {
        Some(stopped) => stopped.to_string(),
        None => platform_fault_of_a_run(execution_id, &format!("{error:#}")),
    }
}

/// Too few judges succeeded. When one of them faulted, the error carries that
/// [`JudgeFault`] beneath the shortfall, so the supervisor can tell it from a
/// failed validation of the worker's output.
fn insufficient_judges_error(message: String, first_fault: Option<JudgeFault>) -> anyhow::Error {
    match first_fault {
        Some(fault) => anyhow::Error::new(fault).context(message),
        None => ValidationStopped(message).into(),
    }
}

// ── Consensus helpers (free functions so validators can reuse them) ───────────

fn compute_consensus_for_strategy(
    results: Vec<(AgentId, GradientResult, f64)>,
    config: &ConsensusConfig,
) -> Result<MultiJudgeConsensus> {
    if results.is_empty() {
        return Err(anyhow!("Cannot compute consensus with zero results"));
    }
    match config.strategy {
        ConsensusStrategy::WeightedAverage => compute_weighted_average(results, config),
        ConsensusStrategy::Majority => compute_majority(results, config),
        ConsensusStrategy::Unanimous => compute_unanimous(results, config),
        ConsensusStrategy::BestOfN => compute_best_of_n(results, config),
    }
}

fn compute_weighted_average(
    results: Vec<(AgentId, GradientResult, f64)>,
    config: &ConsensusConfig,
) -> Result<MultiJudgeConsensus> {
    let total_weight: f64 = results.iter().map(|(_, _, w)| w).sum();
    if total_weight == 0.0 {
        return Err(ValidationStopped("Total weight is zero".to_string()).into());
    }
    let weighted_score: f64 =
        results.iter().map(|(_, r, w)| r.score * w).sum::<f64>() / total_weight;
    let count = results.len() as f64;
    let unweighted_mean: f64 = results.iter().map(|(_, r, _)| r.score).sum::<f64>() / count;
    let variance: f64 = results
        .iter()
        .map(|(_, r, _)| (r.score - unweighted_mean).powi(2))
        .sum::<f64>()
        / count;
    let disagreement_penalty = (variance / 0.25).min(1.0);
    let agreement_factor = 1.0 - disagreement_penalty;
    let avg_judge_confidence: f64 = results
        .iter()
        .map(|(_, r, w)| r.confidence * w)
        .sum::<f64>()
        / total_weight;
    let default_weighting = ConfidenceWeighting::default();
    let weighting = config
        .confidence_weighting
        .as_ref()
        .unwrap_or(&default_weighting);
    let consensus_confidence = agreement_factor * weighting.agreement_factor
        + avg_judge_confidence * weighting.self_confidence_factor;
    Ok(MultiJudgeConsensus {
        final_score: weighted_score,
        consensus_confidence,
        individual_results: results.iter().map(|(id, r, _)| (*id, r.clone())).collect(),
        strategy: "weighted_average".to_string(),
        metadata: std::collections::HashMap::new(),
    })
}

fn compute_majority(
    results: Vec<(AgentId, GradientResult, f64)>,
    config: &ConsensusConfig,
) -> Result<MultiJudgeConsensus> {
    let threshold = config.threshold.unwrap_or(0.7);
    let pass_votes: usize = results
        .iter()
        .filter(|(_, r, _)| r.score >= threshold)
        .count();
    let fail_votes = results.len() - pass_votes;
    let final_score = if pass_votes > fail_votes {
        1.0
    } else if fail_votes > pass_votes {
        0.0
    } else {
        0.5
    };
    let total = results.len() as f64;
    let margin = ((pass_votes as f64 - fail_votes as f64).abs() / total).min(1.0);
    let avg_judge_confidence: f64 =
        results.iter().map(|(_, r, _)| r.confidence).sum::<f64>() / total;
    let consensus_confidence = margin * 0.7 + avg_judge_confidence * 0.3;
    Ok(MultiJudgeConsensus {
        final_score,
        consensus_confidence,
        individual_results: results.iter().map(|(id, r, _)| (*id, r.clone())).collect(),
        strategy: "majority".to_string(),
        metadata: {
            let mut map = std::collections::HashMap::new();
            map.insert("pass_votes".to_string(), serde_json::json!(pass_votes));
            map.insert("fail_votes".to_string(), serde_json::json!(fail_votes));
            map.insert("threshold".to_string(), serde_json::json!(threshold));
            map
        },
    })
}

fn compute_unanimous(
    results: Vec<(AgentId, GradientResult, f64)>,
    config: &ConsensusConfig,
) -> Result<MultiJudgeConsensus> {
    let threshold = config.threshold.unwrap_or(0.7);
    let all_pass = results.iter().all(|(_, r, _)| r.score >= threshold);
    let final_score = if all_pass {
        let count = results.len() as f64;
        results.iter().map(|(_, r, _)| r.score).sum::<f64>() / count
    } else {
        0.0
    };
    let min_confidence = results
        .iter()
        .map(|(_, r, _)| r.confidence)
        .fold(f64::INFINITY, f64::min);
    Ok(MultiJudgeConsensus {
        final_score,
        consensus_confidence: min_confidence,
        individual_results: results.iter().map(|(id, r, _)| (*id, r.clone())).collect(),
        strategy: "unanimous".to_string(),
        metadata: {
            let mut map = std::collections::HashMap::new();
            map.insert("all_pass".to_string(), serde_json::json!(all_pass));
            map.insert("threshold".to_string(), serde_json::json!(threshold));
            map
        },
    })
}

fn compute_best_of_n(
    results: Vec<(AgentId, GradientResult, f64)>,
    config: &ConsensusConfig,
) -> Result<MultiJudgeConsensus> {
    let n = config.n.unwrap_or(results.len());
    if n == 0 {
        return Err(ValidationStopped("BestOfN requires n > 0".to_string()).into());
    }
    let mut sorted_results = results.clone();
    sorted_results.sort_by(|(_, a, _), (_, b, _)| {
        let score_a = a.score * a.confidence;
        let score_b = b.score * b.confidence;
        score_b
            .partial_cmp(&score_a)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let top_n: Vec<_> = sorted_results.iter().take(n).collect();
    let count = top_n.len() as f64;
    let total_weight: f64 = top_n.iter().map(|(_, _, w)| w).sum();
    let final_score = if total_weight > 0.0 {
        top_n.iter().map(|(_, r, w)| r.score * w).sum::<f64>() / total_weight
    } else {
        top_n.iter().map(|(_, r, _)| r.score).sum::<f64>() / count
    };
    let consensus_confidence = top_n.iter().map(|(_, r, _)| r.confidence).sum::<f64>() / count;
    Ok(MultiJudgeConsensus {
        final_score,
        consensus_confidence,
        individual_results: results.iter().map(|(id, r, _)| (*id, r.clone())).collect(),
        strategy: "best_of_n".to_string(),
        metadata: {
            let mut map = std::collections::HashMap::new();
            map.insert("n".to_string(), serde_json::json!(n));
            map.insert("total_judges".to_string(), serde_json::json!(results.len()));
            map
        },
    })
}

// ── SemanticAgentValidator ────────────────────────────────────────────────────

/// Configuration for [`SemanticAgentValidator`].
pub struct SemanticAgentValidatorConfig {
    pub judge_agent_name: String,
    pub criteria: String,
    pub timeout_seconds: u64,
    pub poll_interval_ms: u64,
    pub parent_execution_id: ExecutionId,
    pub tenant_id: TenantId,
}

/// Gradient validator that runs a **judge agent** as a child execution (ADR-016) to
/// semantically evaluate iteration output (ADR-017).
///
/// The judge agent is identified by name via [`AgentLifecycleService::lookup_agent_for_tenant`].
/// It is spawned via [`ExecutionService::start_child_execution`] and polled for
/// completion.  Its last output is read as a verdict by [`read_judge_verdict`].
pub struct SemanticAgentValidator {
    judge_agent_name: String,
    criteria: String,
    timeout_seconds: u64,
    poll_interval_ms: u64,
    agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
    execution_service: Arc<dyn ExecutionService>,
    event_bus: Option<Arc<crate::infrastructure::event_bus::EventBus>>,
    parent_execution_id: ExecutionId,
    tenant_id: TenantId,
    /// Where the judge alias's room is read (U19).
    judge_context: Option<Arc<dyn JudgeContextSource>>,
}

impl SemanticAgentValidator {
    pub fn new(
        config: SemanticAgentValidatorConfig,
        agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
        execution_service: Arc<dyn ExecutionService>,
    ) -> Self {
        Self {
            judge_agent_name: config.judge_agent_name,
            criteria: config.criteria,
            timeout_seconds: config.timeout_seconds,
            poll_interval_ms: config.poll_interval_ms,
            agent_lifecycle_service,
            execution_service,
            event_bus: None,
            parent_execution_id: config.parent_execution_id,
            tenant_id: config.tenant_id,
            judge_context: None,
        }
    }

    /// Read the judge alias's context and output allowance from `source`
    /// (U19).
    pub fn with_judge_context(mut self, source: Option<Arc<dyn JudgeContextSource>>) -> Self {
        self.judge_context = source;
        self
    }

    /// Publish each [`JudgeFault`] of this validator's judge on `event_bus`.
    pub fn with_event_bus(
        mut self,
        event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    ) -> Self {
        self.event_bus = Some(event_bus);
        self
    }
}

#[async_trait::async_trait]
impl GradientValidator for SemanticAgentValidator {
    async fn validate(&self, ctx: &ValidationContext) -> Result<GradientResult> {
        // 1. Resolve judge agent id by name — use visible (cross-tenant) lookup so
        //    aegis-system scoped judges (e.g. agent-generator-judge) are found even
        //    when the caller's tenant is not aegis-system.
        let judge_id = self
            .agent_lifecycle_service
            .lookup_agent_visible_for_tenant(&self.tenant_id, &self.judge_agent_name)
            .await?
            .ok_or_else(|| {
                ValidationStopped(format!("Judge agent '{}' not found", self.judge_agent_name))
            })?;

        let generation_evidence = extract_json_from_text(&ctx.output)
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .or_else(|| serde_json::from_str::<serde_json::Value>(&ctx.output).ok());
        // Use the live trajectory threaded through ValidationContext to avoid the
        // DB fetch race where store_iteration_trajectory may not yet be visible
        // when this validator runs.
        let tool_audit_history = ctx.tool_trajectory.clone();
        let policy_violations = policy_violations_of(
            ctx,
            self.execution_service.as_ref(),
            &self.tenant_id,
            self.parent_execution_id,
        )
        .await;

        // 2. Build input for judge, by the schema it declares.
        let judge = self
            .agent_lifecycle_service
            .get_agent_visible(&self.tenant_id, judge_id)
            .await?;
        let input = ExecutionInput {
            intent: None,
            input: semantic_judge_input(
                ctx,
                &self.criteria,
                generation_evidence,
                &tool_audit_history,
                &policy_violations,
                judge.manifest.spec.input_schema.as_ref(),
            ),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        // 3. Run the judge as a child execution, once more on an unreadable
        //    verdict, when its model holds the whole input (U19).
        let bound = JudgeBound::of(self.judge_context.as_deref(), &judge.manifest);
        run_judge_with_one_rerun(JudgeRun {
            service: self.execution_service.as_ref(),
            tenant_id: &self.tenant_id,
            judge_id,
            judge_name: &self.judge_agent_name,
            input,
            bound,
            parent_execution_id: self.parent_execution_id,
            caller: &crate::domain::iam::UserIdentity::internal_service(
                crate::application::validation_service::JUDGE_SERVICE,
            ),
            timeout_seconds: self.timeout_seconds,
            poll_interval_ms: self.poll_interval_ms,
            event_bus: self.event_bus.as_deref(),
        })
        .await
    }
}

// ── MultiJudgeAgentValidator ──────────────────────────────────────────────────

/// Configuration for [`MultiJudgeAgentValidator`].
pub struct MultiJudgeAgentValidatorConfig {
    pub judges: Vec<String>,
    pub consensus_config: ConsensusConfig,
    pub min_judges_required: usize,
    pub criteria: String,
    pub timeout_seconds: u64,
    pub poll_interval_ms: u64,
    pub parent_execution_id: ExecutionId,
    pub tenant_id: TenantId,
}

/// Gradient validator that runs **multiple judge agents** as parallel child executions
/// (ADR-016) and aggregates their [`GradientResult`]s via a [`ConsensusConfig`] (ADR-017).
///
/// The final [`GradientResult`] has the consensus `score` and `confidence`, with the
/// full [`MultiJudgeConsensus`] packed into `metadata["consensus"]` so the pipeline
/// can store it on the iteration for later audit.
pub struct MultiJudgeAgentValidator {
    judges: Vec<String>,
    consensus_config: ConsensusConfig,
    min_judges_required: usize,
    criteria: String,
    timeout_seconds: u64,
    poll_interval_ms: u64,
    agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
    execution_service: Arc<dyn ExecutionService>,
    event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    parent_execution_id: ExecutionId,
    tenant_id: TenantId,
    /// Where each judge alias's room is read (U19).
    judge_context: Option<Arc<dyn JudgeContextSource>>,
}

impl MultiJudgeAgentValidator {
    pub fn new(
        config: MultiJudgeAgentValidatorConfig,
        agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
        execution_service: Arc<dyn ExecutionService>,
        event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    ) -> Self {
        Self {
            judges: config.judges,
            consensus_config: config.consensus_config,
            min_judges_required: config.min_judges_required,
            criteria: config.criteria,
            timeout_seconds: config.timeout_seconds,
            poll_interval_ms: config.poll_interval_ms,
            agent_lifecycle_service,
            execution_service,
            event_bus,
            parent_execution_id: config.parent_execution_id,
            tenant_id: config.tenant_id,
            judge_context: None,
        }
    }

    /// Read each judge alias's context and output allowance from `source`
    /// (U19).
    pub fn with_judge_context(mut self, source: Option<Arc<dyn JudgeContextSource>>) -> Self {
        self.judge_context = source;
        self
    }
}

#[async_trait::async_trait]
impl GradientValidator for MultiJudgeAgentValidator {
    async fn validate(&self, ctx: &ValidationContext) -> Result<GradientResult> {
        if self.judges.is_empty() {
            return Err(ValidationStopped(
                "MultiJudge validator has no judges configured".to_string(),
            )
            .into());
        }

        // 1. Resolve all judge agent ids — use visible (cross-tenant) lookup so
        //    aegis-system scoped judges are found even when the caller's tenant
        //    is not aegis-system. Each judge's input is built by the schema it
        //    declares.
        let policy_violations = policy_violations_of(
            ctx,
            self.execution_service.as_ref(),
            &self.tenant_id,
            self.parent_execution_id,
        )
        .await;
        let mut judge_ids: Vec<(AgentId, String, f64, JudgeBound, serde_json::Value)> = Vec::new();
        for name in &self.judges {
            let id = self
                .agent_lifecycle_service
                .lookup_agent_visible_for_tenant(&self.tenant_id, name)
                .await?
                .ok_or_else(|| ValidationStopped(format!("Judge agent '{name}' not found")))?;
            let judge = self
                .agent_lifecycle_service
                .get_agent_visible(&self.tenant_id, id)
                .await?;
            let bound = JudgeBound::of(self.judge_context.as_deref(), &judge.manifest);
            let input = multi_judge_input(
                ctx,
                &self.criteria,
                &policy_violations,
                judge.manifest.spec.input_schema.as_ref(),
            );
            judge_ids.push((id, name.clone(), 1.0, bound, input)); // Equal weight by default.
        }

        // 2. Spawn all judges as parallel child executions.
        let mut futures = Vec::new();
        for (judge_id, judge_name, weight, bound, input) in &judge_ids {
            let svc = self.execution_service.clone();
            let bound = *bound;
            let payload = input.clone();
            let jid = *judge_id;
            let judge_name = judge_name.clone();
            let w = *weight;
            let parent_id = self.parent_execution_id;
            let timeout = self.timeout_seconds;
            let poll_interval = self.poll_interval_ms;
            let tenant = self.tenant_id.clone();
            let event_bus = self.event_bus.clone();

            futures.push(tokio::spawn(async move {
                let exec_input = ExecutionInput {
                    intent: None,
                    input: payload,
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                };
                let result = run_judge_with_one_rerun(JudgeRun {
                    service: svc.as_ref(),
                    tenant_id: &tenant,
                    judge_id: jid,
                    judge_name: &judge_name,
                    input: exec_input,
                    bound,
                    parent_execution_id: parent_id,
                    caller: &crate::domain::iam::UserIdentity::internal_service(
                        crate::application::validation_service::JUDGE_SERVICE,
                    ),
                    timeout_seconds: timeout,
                    poll_interval_ms: poll_interval,
                    event_bus: Some(event_bus.as_ref()),
                })
                .await?;
                Ok::<(AgentId, GradientResult, f64), anyhow::Error>((jid, result, w))
            }));
        }

        // 3. Collect results.
        let mut results: Vec<(AgentId, GradientResult, f64)> = Vec::new();
        let mut first_fault: Option<JudgeFault> = None;
        let mut failures: Vec<String> = Vec::new();
        for future in futures {
            match future.await {
                Ok(Ok(triple)) => results.push(triple),
                Ok(Err(e)) => {
                    tracing::warn!("MultiJudge: judge failed: {}", e);
                    keep_first_judge_fault(&mut first_fault, &e);
                    failures.push(judge_failure_of(self.parent_execution_id, &e));
                }
                Err(e) => tracing::error!("MultiJudge: join error: {}", e),
            }
        }

        if results.len() < self.min_judges_required {
            return Err(insufficient_judges_error(
                judges_shortfall(
                    "MultiJudge: insufficient judges succeeded",
                    results.len(),
                    self.min_judges_required,
                    self.judges.len(),
                    &failures,
                ),
                first_fault,
            ));
        }

        // 4. Compute consensus.
        let consensus = compute_consensus_for_strategy(results.clone(), &self.consensus_config)?;

        // 5. Publish consensus event.
        self.event_bus
            .publish_execution_event(crate::domain::events::ExecutionEvent::Validation(
                crate::domain::events::ValidationEvent::MultiJudgeConsensus {
                    execution_id: self.parent_execution_id,
                    agent_id: results.first().map(|(id, _, _)| *id).unwrap_or_default(),
                    judge_scores: consensus
                        .individual_results
                        .iter()
                        .map(|(id, r)| (*id, r.score))
                        .collect(),
                    final_score: consensus.final_score,
                    confidence: consensus.consensus_confidence,
                    reached_at: chrono::Utc::now(),
                },
            ));

        // 7. Pack full consensus into result metadata for the pipeline to store.
        let consensus_value = serde_json::to_value(&consensus)?;
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("consensus".to_string(), consensus_value);

        Ok(GradientResult {
            score: consensus.final_score,
            confidence: consensus.consensus_confidence,
            reasoning: format!(
                "MultiJudge consensus via {} strategy ({} judges)",
                consensus.strategy,
                consensus.individual_results.len()
            ),
            signals: vec![],
            metadata,
        })
    }
}

// ── A tenant's own checks ─────────────────────────────────────────────────────

/// A manifest's own schema or pattern over the output, run apart from the
/// threads that serve everybody.
struct ApartValidator {
    tenant_id: TenantId,
    checks: Arc<OutputGradientValidator>,
}

impl ApartValidator {
    fn new(tenant_id: &TenantId, checks: OutputGradientValidator) -> Self {
        Self {
            tenant_id: tenant_id.clone(),
            checks: Arc::new(checks),
        }
    }
}

#[async_trait::async_trait]
impl GradientValidator for ApartValidator {
    async fn validate(&self, ctx: &ValidationContext) -> Result<GradientResult> {
        let (checks, output) = (self.checks.clone(), ctx.output.clone());
        work_apart::run(&self.tenant_id, move || checks.check(&output)).await?
    }
}

// ── Pipeline factory ──────────────────────────────────────────────────────────

/// Build a [`ValidationPipeline`] from an agent manifest's `validation` list
/// ([`ValidatorSpec`]).
///
/// Each spec produces one [`ValidatorEntry`] with its own `min_score` /
/// `min_confidence`.  `Semantic` and `MultiJudge` entries spawn judge agents as
/// child executions (ADR-016); no LLM is called directly from the orchestrator host.
pub fn build_validation_pipeline(
    validators: &[ValidatorSpec],
    agent_lifecycle_service: Arc<dyn AgentLifecycleService>,
    execution_service: Arc<dyn ExecutionService>,
    event_bus: Arc<crate::infrastructure::event_bus::EventBus>,
    parent_execution_id: ExecutionId,
    tenant_id: TenantId,
    judge_context: Option<Arc<dyn JudgeContextSource>>,
) -> ValidationPipeline {
    let mut entries: Vec<ValidatorEntry> = Vec::new();

    for spec in validators {
        match spec {
            ValidatorSpec::ExitCode {
                expected,
                min_score,
            } => {
                entries.push(ValidatorEntry {
                    kind: ValidatorKind::System,
                    validator: Box::new(
                        SystemGradientValidator::new(true, false)
                            .with_expected_exit_code(*expected),
                    ),
                    min_score: *min_score,
                    min_confidence: 0.0,
                });
            }
            ValidatorSpec::JsonSchema { schema, min_score } => {
                entries.push(ValidatorEntry {
                    kind: ValidatorKind::Output,
                    validator: Box::new(ApartValidator::new(
                        &tenant_id,
                        OutputGradientValidator::new(
                            "json".to_string(),
                            Some(schema.clone()),
                            None,
                        ),
                    )),
                    min_score: *min_score,
                    min_confidence: 0.0,
                });
            }
            ValidatorSpec::Regex {
                pattern,
                target,
                min_score,
            } => {
                entries.push(ValidatorEntry {
                    kind: ValidatorKind::Output,
                    validator: Box::new(ApartValidator::new(
                        &tenant_id,
                        OutputGradientValidator::new(target.clone(), None, Some(pattern.clone())),
                    )),
                    min_score: *min_score,
                    min_confidence: 0.0,
                });
            }
            ValidatorSpec::Semantic {
                judge_agent,
                criteria,
                min_score,
                min_confidence,
                timeout_seconds,
            } => {
                entries.push(ValidatorEntry {
                    kind: ValidatorKind::Semantic,
                    validator: Box::new(
                        SemanticAgentValidator::new(
                            SemanticAgentValidatorConfig {
                                judge_agent_name: judge_agent.clone(),
                                criteria: criteria.clone(),
                                timeout_seconds: *timeout_seconds,
                                poll_interval_ms: 500,
                                parent_execution_id,
                                tenant_id: tenant_id.clone(),
                            },
                            agent_lifecycle_service.clone(),
                            execution_service.clone(),
                        )
                        .with_event_bus(event_bus.clone())
                        .with_judge_context(judge_context.clone()),
                    ),
                    min_score: *min_score,
                    min_confidence: *min_confidence,
                });
            }
            ValidatorSpec::MultiJudge {
                judges,
                consensus,
                min_judges_required,
                criteria,
                min_score,
                min_confidence,
                timeout_seconds,
            } => {
                let consensus_config = ConsensusConfig {
                    strategy: *consensus,
                    threshold: None,
                    min_agreement_confidence: None,
                    n: None,
                    min_judges_required: *min_judges_required,
                    confidence_weighting: None,
                };
                entries.push(ValidatorEntry {
                    kind: ValidatorKind::MultiJudge,
                    validator: Box::new(
                        MultiJudgeAgentValidator::new(
                            MultiJudgeAgentValidatorConfig {
                                judges: judges.clone(),
                                consensus_config,
                                min_judges_required: *min_judges_required,
                                criteria: criteria.clone(),
                                timeout_seconds: *timeout_seconds,
                                poll_interval_ms: 500,
                                parent_execution_id,
                                tenant_id: tenant_id.clone(),
                            },
                            agent_lifecycle_service.clone(),
                            execution_service.clone(),
                            event_bus.clone(),
                        )
                        .with_judge_context(judge_context.clone()),
                    ),
                    min_score: *min_score,
                    min_confidence: *min_confidence,
                });
            }
        }
    }

    ValidationPipeline::new(entries)
}

/// Each `program_check` that `aegis.agent.create` or `aegis.agent.update`
/// answered in the worker's tool calls, with the agent it checked, for the
/// judge to read (AEGIS ADR-005 O7c).
pub(crate) fn program_checks_of(
    trajectory: &[crate::domain::execution::TrajectoryStep],
) -> Vec<serde_json::Value> {
    trajectory
        .iter()
        .filter(|step| {
            matches!(
                step.tool_name.as_str(),
                "aegis.agent.create" | "aegis.agent.update"
            )
        })
        .filter_map(|step| {
            let result: serde_json::Value =
                serde_json::from_str(step.result_json.as_deref()?).ok()?;
            let check = result.get("program_check")?.clone();
            Some(serde_json::json!({
                "tool": step.tool_name,
                "name": result.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "program_check": check,
                "errors": result.get("errors").cloned().unwrap_or(serde_json::Value::Null),
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        judge_ended_error, judge_poll_interval, judge_seconds, run_judge_with_one_rerun,
        JudgeBound, JudgeRun,
    };
    use crate::application::execution::ExecutionService;
    use crate::domain::agent::AgentId;
    use crate::domain::events::ExecutionEvent;
    use crate::domain::execution::{
        Execution, ExecutionId, ExecutionInput, ExecutionStatus, Iteration, LlmInteraction,
        TrajectoryStep,
    };
    use crate::domain::goal::JudgeContext;
    use crate::domain::iam::UserIdentity;
    use crate::domain::shared_kernel::TenantId;
    use crate::infrastructure::event_bus::DomainEvent;
    use anyhow::{bail, Result};
    use async_trait::async_trait;
    use futures::Stream;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::time::Duration;

    /// A judge execution as the poll loop reads it once it has ended.
    fn ended_judge(status: ExecutionStatus, error: Option<&str>) -> Execution {
        let input =
            serde_json::from_value(serde_json::json!({ "input": {} })).expect("a judge's input");
        let mut exec = Execution::new(AgentId::new(), input, 1, "judge".to_string());
        exec.status = status;
        exec.error = error.map(str::to_string);
        exec
    }

    /// A judge that failed names its own error and its execution id, so the
    /// failure text of the run it judged carries the judge's cause.
    #[test]
    fn a_failed_judge_names_its_error_and_execution_id() {
        let exec = ended_judge(ExecutionStatus::Failed, Some("model refused: token budget"));
        let text = judge_ended_error("email-draft-judge", &exec);
        assert_eq!(
            text,
            format!(
                "Judge 'email-draft-judge' failed: model refused: token budget \
                 (judge execution {})",
                exec.id
            )
        );
    }

    /// A judge that was cancelled with no error stored says it was cancelled,
    /// with its execution id.
    #[test]
    fn a_cancelled_judge_with_no_error_says_it_was_cancelled() {
        let exec = ended_judge(ExecutionStatus::Cancelled, None);
        let text = judge_ended_error("email-draft-judge", &exec);
        assert_eq!(
            text,
            format!(
                "Judge 'email-draft-judge' was cancelled (judge execution {})",
                exec.id
            )
        );
    }

    #[test]
    fn judge_poll_interval_rejects_zero() {
        let err = judge_poll_interval(0).expect_err("zero interval should fail");
        assert!(err
            .to_string()
            .contains("poll_interval_ms must be greater than 0"));
    }

    /// A judge's time reads in whole seconds when whole, else to the
    /// millisecond.
    #[test]
    fn judge_seconds_reads_whole_seconds_and_milliseconds() {
        assert_eq!(judge_seconds(Duration::from_secs(2)), "2");
        assert_eq!(judge_seconds(Duration::from_millis(2450)), "2.45");
        assert_eq!(judge_seconds(Duration::from_millis(400)), "0.4");
        assert_eq!(judge_seconds(Duration::from_millis(1005)), "1.005");
    }

    /// A judge whose first run completes at `faults_at` with an answer that
    /// is no verdict, and whose later runs never end; it records the time
    /// each run was started.
    struct FaultsOnceThenRuns {
        faults_at: Duration,
        clock: tokio::time::Instant,
        starts: Mutex<Vec<(ExecutionId, Duration)>>,
        /// The tenant of the judge's stored parent, when it has one.
        parent_tenant: Option<TenantId>,
    }

    impl FaultsOnceThenRuns {
        fn new(faults_at: Duration) -> Self {
            Self {
                faults_at,
                clock: tokio::time::Instant::now(),
                starts: Mutex::new(Vec::new()),
                parent_tenant: None,
            }
        }

        /// When each run was started, from the clock's start.
        fn started_at(&self) -> Vec<Duration> {
            let starts = self.starts.lock().expect("the starts");
            starts.iter().map(|(_, at)| *at).collect()
        }
    }

    #[async_trait]
    impl ExecutionService for FaultsOnceThenRuns {
        async fn start_execution(
            &self,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _security_context_name: String,
            _identity: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            bail!("a judge is started as a child")
        }

        async fn start_execution_with_id(
            &self,
            _execution_id: ExecutionId,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _security_context_name: String,
            _identity: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            bail!("a judge is started as a child")
        }

        async fn start_child_execution(
            &self,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _parent_execution_id: ExecutionId,
        ) -> Result<ExecutionId> {
            let id = ExecutionId::new();
            let at = self.clock.elapsed();
            self.starts.lock().expect("the starts").push((id, at));
            Ok(id)
        }

        async fn get_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            id: ExecutionId,
        ) -> Result<Execution> {
            let (run, started_at) = {
                let starts = self.starts.lock().expect("the starts");
                let run = starts
                    .iter()
                    .position(|(started, _)| *started == id)
                    .expect("a started judge");
                (run, starts[run].1)
            };
            let mut exec = Execution::new(AgentId::new(), judge_input(), 1, "judge".to_string());
            exec.start();
            if run == 0 && self.clock.elapsed() >= started_at + self.faults_at {
                exec.start_iteration("judge".to_string())
                    .expect("an iteration");
                exec.complete_iteration("I cannot score this answer.".to_string());
                exec.complete();
            }
            Ok(exec)
        }

        async fn get_execution_unscoped(&self, _id: ExecutionId) -> Result<Execution> {
            let Some(tenant_id) = self.parent_tenant.clone() else {
                bail!("the judge's parent is stored nowhere")
            };
            let mut parent = Execution::new(AgentId::new(), judge_input(), 1, "run".to_string());
            parent.tenant_id = tenant_id;
            Ok(parent)
        }

        async fn get_iterations_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _exec_id: ExecutionId,
        ) -> Result<Vec<Iteration>> {
            bail!("a judge's iterations are read from its execution")
        }

        async fn cancel_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            bail!("no judge is cancelled here")
        }

        async fn stream_execution(
            &self,
            _id: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
            bail!("no judge is streamed")
        }

        async fn stream_agent_events(
            &self,
            _id: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            bail!("no judge is streamed")
        }

        async fn list_executions_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _agent_id: Option<AgentId>,
            _workflow_id: Option<crate::domain::workflow::WorkflowId>,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<Execution>> {
            bail!("no judge is listed")
        }

        async fn delete_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            bail!("no judge is deleted")
        }

        async fn record_llm_interaction(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _interaction: LlmInteraction,
        ) -> Result<()> {
            bail!("a judge records nothing here")
        }

        async fn store_iteration_trajectory(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _trajectory: Vec<TrajectoryStep>,
        ) -> Result<()> {
            bail!("a judge stores nothing here")
        }
    }

    fn judge_input() -> ExecutionInput {
        serde_json::from_value(serde_json::json!({ "input": {} })).expect("a judge's input")
    }

    /// A judge is started in the run it judges only when that run is of the
    /// tenant the verdict is asked in; in another tenant's run no judge
    /// starts (ITEM-443).
    #[tokio::test(start_paused = true)]
    async fn no_judge_is_started_in_another_tenants_run() {
        let tenant = TenantId::system();
        let other = TenantId::for_consumer_user("user-b-sub").expect("consumer tenant");
        for (parent_tenant, starts) in [(tenant.clone(), 1), (other.clone(), 0)] {
            let mut service = FaultsOnceThenRuns::new(Duration::from_secs(60));
            service.parent_tenant = Some(parent_tenant.clone());
            let error = run_judge_with_one_rerun(JudgeRun {
                service: &service,
                tenant_id: &tenant,
                judge_id: AgentId::new(),
                judge_name: "email-draft-judge",
                input: judge_input(),
                bound: JudgeBound {
                    context: JudgeContext::UNCONFIGURED,
                    reserve_bytes: 0,
                },
                parent_execution_id: ExecutionId::new(),
                caller: &crate::domain::iam::UserIdentity::internal_service(
                    crate::application::validation_service::JUDGE_SERVICE,
                ),
                timeout_seconds: 1,
                poll_interval_ms: 100,
                event_bus: None,
            })
            .await
            .expect_err("this judge never answers");
            assert_eq!(
                service.started_at().len(),
                starts,
                "a judged run of tenant {parent_tenant}: {error:#}"
            );
            assert!(!format!("{error:#}").contains(other.as_str()), "{error:#}");
        }
    }

    /// AEGIS ADR-141, Update `tries-end-names-their-cause-2026-10-16`, clause
    /// 11 and Trigger (k): a judge's `timeout_seconds` bounds its run and its
    /// one re-run together. A judge of 5 s whose first run faults at 3 s has
    /// its re-run ended at 2 s, the timed-out sentence naming the re-run's 2
    /// s; before, the re-run had 5 s of its own and the judge took 8 s.
    #[tokio::test(start_paused = true)]
    async fn a_judges_rerun_is_ended_at_the_time_its_first_run_left() {
        let service = FaultsOnceThenRuns::new(Duration::from_secs(3));
        let tenant = TenantId::system();
        let started = tokio::time::Instant::now();

        let result = run_judge_with_one_rerun(JudgeRun {
            service: &service,
            tenant_id: &tenant,
            judge_id: AgentId::new(),
            judge_name: "email-draft-judge",
            input: judge_input(),
            bound: JudgeBound {
                context: JudgeContext::UNCONFIGURED,
                reserve_bytes: 0,
            },
            parent_execution_id: ExecutionId::new(),
            caller: &crate::domain::iam::UserIdentity::internal_service(
                crate::application::validation_service::JUDGE_SERVICE,
            ),
            timeout_seconds: 5,
            poll_interval_ms: 100,
            event_bus: None,
        })
        .await;
        let ended_after = started.elapsed();

        let mut complaints = Vec::new();
        let expected = "Judge 'email-draft-judge' timed out after 2 seconds";
        match &result {
            Err(error) if format!("{error:#}").contains(expected) => {}
            other => complaints.push(format!(
                "the judge ended {other:?}, expected \"{expected}\""
            )),
        }
        let started_at = service.started_at();
        if started_at != vec![Duration::ZERO, Duration::from_secs(3)] {
            complaints.push(format!(
                "the judge's runs started at {started_at:?}, expected [0s, 3s]"
            ));
        }
        if ended_after != Duration::from_secs(5) {
            complaints.push(format!(
                "the judge ended {ended_after:?} after it started, expected 5s"
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
}

/// A manifest's `- type: exit_code` validator, built into the pipeline the
/// supervisor runs after each try, passes when the try's last exit code is the
/// spec's `expected` code (default 0) and fails otherwise.
#[cfg(test)]
mod disagreeing_judges_tests {
    use super::compute_consensus_for_strategy;
    use crate::domain::agent::AgentId;
    use crate::domain::validation::GradientResult;
    use crate::domain::workflow::{ConsensusConfig, ConsensusStrategy};
    use std::collections::HashMap;

    fn verdict(score: f64, confidence: f64) -> (AgentId, GradientResult, f64) {
        let result = GradientResult {
            score,
            confidence,
            reasoning: String::new(),
            signals: Vec::new(),
            metadata: HashMap::new(),
        };
        (AgentId::new(), result, 1.0)
    }

    /// Two judges of equal weight that disagree, one passing at 0.9 and one
    /// failing at 0.3 under a threshold of 0.7: the score and the confidence
    /// `strategy` combines them into, and how many verdicts it kept.
    fn combined(strategy: ConsensusStrategy, n: Option<usize>) -> (f64, f64, usize) {
        let config = ConsensusConfig {
            strategy,
            threshold: Some(0.7),
            min_agreement_confidence: None,
            n,
            min_judges_required: 1,
            confidence_weighting: None,
        };
        let consensus =
            compute_consensus_for_strategy(vec![verdict(0.9, 0.9), verdict(0.3, 0.6)], &config)
                .expect("two verdicts combine");
        (
            consensus.final_score,
            consensus.consensus_confidence,
            consensus.individual_results.len(),
        )
    }

    fn assert_combined(strategy: ConsensusStrategy, n: Option<usize>, score: f64, confidence: f64) {
        let (got_score, got_confidence, kept) = combined(strategy, n);
        assert!((got_score - score).abs() < 1e-9, "score {got_score}");
        assert!(
            (got_confidence - confidence).abs() < 1e-9,
            "confidence {got_confidence}"
        );
        assert_eq!(kept, 2, "both judges' own verdicts are kept");
    }

    /// The scores' variance, 0.09, is 0.36 of the largest there can be, so
    /// they agree by 0.64: 0.64 x 0.7 + the mean confidence 0.75 x 0.3.
    #[test]
    fn a_weighted_average_lies_between_them_and_is_less_sure() {
        assert_combined(ConsensusStrategy::WeightedAverage, None, 0.6, 0.673);
    }

    #[test]
    fn a_majority_of_one_against_one_is_a_tie() {
        assert_combined(ConsensusStrategy::Majority, None, 0.5, 0.225);
    }

    #[test]
    fn unanimity_fails_on_the_one_that_failed() {
        assert_combined(ConsensusStrategy::Unanimous, None, 0.0, 0.6);
    }

    #[test]
    fn the_best_one_of_two_is_the_surer_pass() {
        assert_combined(ConsensusStrategy::BestOfN, Some(1), 0.9, 0.9);
    }
}

#[cfg(test)]
mod exit_code_pipeline_tests {
    use super::build_validation_pipeline;
    use crate::application::execution::ExecutionService;
    use crate::domain::agent::{AgentId, ValidatorSpec};
    use crate::domain::events::ExecutionEvent;
    use crate::domain::execution::{
        Execution, ExecutionId, ExecutionInput, Iteration, LlmInteraction, TrajectoryStep,
    };
    use crate::domain::iam::UserIdentity;
    use crate::domain::shared_kernel::TenantId;
    use crate::domain::validation::{ValidationContext, ValidationPipeline};
    use crate::infrastructure::event_bus::{DomainEvent, EventBus};
    use crate::infrastructure::repositories::InMemoryAgentRepository;
    use anyhow::{bail, Result};
    use async_trait::async_trait;
    use futures::Stream;
    use std::pin::Pin;
    use std::sync::Arc;

    /// No exit-code check starts or reads an execution; every call fails.
    struct NoExecutions;

    #[async_trait]
    impl ExecutionService for NoExecutions {
        async fn start_execution(
            &self,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _security_context_name: String,
            _identity: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            bail!("an exit-code check starts no execution")
        }

        async fn start_execution_with_id(
            &self,
            _execution_id: ExecutionId,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _security_context_name: String,
            _identity: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            bail!("an exit-code check starts no execution")
        }

        async fn start_child_execution(
            &self,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _parent_execution_id: ExecutionId,
        ) -> Result<ExecutionId> {
            bail!("an exit-code check starts no execution")
        }

        async fn get_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<Execution> {
            bail!("an exit-code check reads no execution")
        }

        async fn get_execution_unscoped(&self, _id: ExecutionId) -> Result<Execution> {
            bail!("an exit-code check reads no execution")
        }

        async fn get_iterations_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _exec_id: ExecutionId,
        ) -> Result<Vec<Iteration>> {
            bail!("an exit-code check reads no execution")
        }

        async fn cancel_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            bail!("an exit-code check cancels no execution")
        }

        async fn stream_execution(
            &self,
            _id: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
            bail!("an exit-code check streams no execution")
        }

        async fn stream_agent_events(
            &self,
            _id: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            bail!("an exit-code check streams no events")
        }

        async fn list_executions_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _agent_id: Option<AgentId>,
            _workflow_id: Option<crate::domain::workflow::WorkflowId>,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<Execution>> {
            bail!("an exit-code check lists no execution")
        }

        async fn delete_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            bail!("an exit-code check deletes no execution")
        }

        async fn record_llm_interaction(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _interaction: LlmInteraction,
        ) -> Result<()> {
            bail!("an exit-code check records nothing")
        }

        async fn store_iteration_trajectory(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _trajectory: Vec<TrajectoryStep>,
        ) -> Result<()> {
            bail!("an exit-code check stores nothing")
        }
    }

    /// The pipeline the supervisor would run for a manifest whose
    /// `spec.execution.validation` is `validation_yaml`, and the specs the
    /// manifest's YAML parsed to.
    fn pipeline_from(validation_yaml: &str) -> (Vec<ValidatorSpec>, ValidationPipeline) {
        let specs: Vec<ValidatorSpec> =
            serde_yaml::from_str(validation_yaml).expect("the validation list parses");
        let pipeline = build_validation_pipeline(
            &specs,
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(NoExecutions),
            Arc::new(EventBus::new(16)),
            ExecutionId::new(),
            TenantId::system(),
            None,
        );
        (specs, pipeline)
    }

    /// A try that ended with `exit_code`, printing nothing on stderr.
    fn try_ended_with(exit_code: i64) -> ValidationContext {
        ValidationContext {
            task: "exit with the expected code".to_string(),
            output: "done".to_string(),
            exit_code,
            stderr: String::new(),
            worker_mounts: Vec::new(),
            policy_violations: Vec::new(),
            tool_trajectory: Vec::new(),
        }
    }

    /// Whether the pipeline passes a try that ended with `exit_code`, and why
    /// not when it does not.
    async fn verdict(pipeline: &ValidationPipeline, exit_code: i64) -> (bool, Option<String>) {
        let result = pipeline
            .validate(&try_ended_with(exit_code))
            .await
            .expect("an exit-code check runs");
        (result.passed, result.blocking_reason)
    }

    const EXPECTS_TWO: &str = "- type: exit_code\n  expected: 2\n";
    const EXPECTS_DEFAULT: &str = "- type: exit_code\n";

    #[test]
    fn the_manifest_parser_reads_expected_from_an_exit_code_validator() {
        let (specs, _) = pipeline_from(EXPECTS_TWO);
        assert_eq!(
            specs,
            vec![ValidatorSpec::ExitCode {
                expected: 2,
                min_score: 1.0,
            }]
        );
        let (specs, _) = pipeline_from(EXPECTS_DEFAULT);
        assert_eq!(
            specs,
            vec![ValidatorSpec::ExitCode {
                expected: 0,
                min_score: 1.0,
            }]
        );
    }

    #[tokio::test]
    async fn an_exit_code_validator_expecting_2_passes_a_try_that_exited_2() {
        let (_, pipeline) = pipeline_from(EXPECTS_TWO);
        let (passed, reason) = verdict(&pipeline, 2).await;
        assert!(
            passed,
            "expected: 2 failed a try that exited 2: {}",
            reason.unwrap_or_default()
        );
    }

    #[tokio::test]
    async fn an_exit_code_validator_expecting_2_fails_a_try_that_exited_0() {
        let (_, pipeline) = pipeline_from(EXPECTS_TWO);
        let (passed, _) = verdict(&pipeline, 0).await;
        assert!(!passed, "expected: 2 passed a try that exited 0");
    }

    #[tokio::test]
    async fn an_exit_code_validator_without_expected_passes_a_try_that_exited_0() {
        let (_, pipeline) = pipeline_from(EXPECTS_DEFAULT);
        let (passed, reason) = verdict(&pipeline, 0).await;
        assert!(
            passed,
            "the default exit-code check failed a try that exited 0: {}",
            reason.unwrap_or_default()
        );
    }

    #[tokio::test]
    async fn an_exit_code_validator_without_expected_fails_a_try_that_exited_1() {
        let (_, pipeline) = pipeline_from(EXPECTS_DEFAULT);
        let (passed, _) = verdict(&pipeline, 1).await;
        assert!(
            !passed,
            "the default exit-code check passed a try that exited 1"
        );
    }
}

/// The contract between the validation service and the built-in judges: the
/// input the service builds for a judge is valid against that judge's own
/// declared `spec.input_schema`, with the request's context and without it.
/// A top-level judge start checks its input against the schema (ADR-092 D7),
/// so a builder or a schema that drifts apart refuses every such start; this
/// fails CI instead. Every `*-judge.yaml` under `cli/templates/agents` is read,
/// so a new built-in judge is held to it without being listed here.
#[cfg(test)]
mod judge_input_contract_tests {
    use super::{
        judge_could_not_start, judge_failure_of, judge_input_payload, judge_start_input,
        judges_shortfall, multi_judge_input, semantic_judge_input, ExecutionId, ValidationStopped,
    };
    use crate::domain::validation::{ValidationContext, ValidationRequest};
    use serde_json::{json, Value};

    /// The judges another builder starts, each with context it always has:
    /// `goal-judge` by the goal service, `tool-call-policy-judge` by the
    /// inner-loop tool judge. Their required inputs are that context, so
    /// without it only "no null" is asked of them.
    const STARTED_WITH_THEIR_OWN_CONTEXT: &[&str] = &["goal-judge", "tool-call-policy-judge"];

    /// The properties the service fills from the request itself, never from
    /// its context.
    const FROM_THE_REQUEST: &[&str] = &[
        "generated_manifest",
        "output",
        "generated_workflow",
        "user_objective",
        "task",
        "criteria",
        "validation_context",
    ];

    /// Every built-in judge: its name and its declared input_schema.
    fn built_in_judges() -> Vec<(String, Value)> {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cli/templates/agents");
        let mut judges = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("the built-in agent templates") {
            let path = entry.expect("a template").path();
            let file = path
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or_default();
            if !file.ends_with("-judge.yaml") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("a judge template");
            let manifest: Value = serde_yaml::from_str(&text).expect("a judge template parses");
            let name = manifest["metadata"]["name"]
                .as_str()
                .expect("a judge has a name")
                .to_string();
            let schema = manifest["spec"]["input_schema"].clone();
            assert!(schema.is_object(), "{name} declares no input_schema");
            judges.push((name, schema));
        }
        judges.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(
            judges.len() >= 3,
            "fewer built-in judges than code-quality-judge, agent-generator-judge and \
             workflow-generator-judge: {:?}",
            judges.iter().map(|(n, _)| n).collect::<Vec<_>>()
        );
        judges
    }

    fn properties(schema: &Value) -> serde_json::Map<String, Value> {
        schema["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    /// A value of the property's declared type.
    fn sample(property: &Value) -> Value {
        let kind = match &property["type"] {
            Value::String(kind) => kind.as_str(),
            Value::Array(kinds) => kinds.first().and_then(Value::as_str).unwrap_or("string"),
            _ => "string",
        };
        match kind {
            "object" => json!({ "sample": true }),
            "array" => match property["items"]["type"].as_str() {
                Some("string") => json!(["/workspace"]),
                Some("object") => json!([{ "sample": true }]),
                _ => json!([]),
            },
            "integer" => json!(1),
            "number" => json!(0.5),
            "boolean" => json!(true),
            _ => json!("sample"),
        }
    }

    fn request(context: Option<Value>) -> ValidationRequest {
        ValidationRequest {
            content: "apiVersion: 100monkeys.ai/v1\nkind: Workflow\n".to_string(),
            criteria: "Evaluate this workflow manifest.".to_string(),
            context,
        }
    }

    /// The schema's complaints about `instance`, one line each.
    fn complaints(schema: &Value, instance: &Value) -> Vec<String> {
        let validator = jsonschema::validator_for(schema).expect("a judge's schema compiles");
        validator
            .iter_errors(instance)
            .map(|e| e.to_string())
            .collect()
    }

    fn nulls(payload: &serde_json::Map<String, Value>) -> Vec<String> {
        payload
            .iter()
            .filter(|(_, v)| v.is_null())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Each declared property is filled by its canonical name: the content,
    /// the criteria, the judge's own name, and any other from the request's
    /// context by its name (ADR-092 D10). One the context has not is left out.
    #[test]
    fn a_judges_declared_properties_are_filled_by_their_canonical_names() {
        let schema = json!({
            "type": "object",
            "properties": {
                "output": { "type": "string" },
                "criteria": { "type": "string" },
                "validation_context": { "type": "string" },
                "exit_code": { "type": "integer" },
                "stderr": { "type": "string" }
            }
        });
        let request = request(Some(json!({ "exit_code": 3, "not_declared": true })));
        let (intent, input) = judge_start_input(Some(&schema), &request, "my-judge");
        assert_eq!(intent, None);
        assert_eq!(
            input,
            json!({
                "output": request.content,
                "criteria": request.criteria,
                "validation_context": "my-judge",
                "exit_code": 3
            })
        );
    }

    /// A judge with no `input_schema` gets the criteria as its intent and the
    /// content as it is (ADR-092 D10).
    #[test]
    fn a_judge_without_an_input_schema_gets_the_criteria_and_the_plain_content() {
        let request = request(Some(json!({ "exit_code": 3 })));
        let (intent, input) = judge_start_input(None, &request, "my-judge");
        assert_eq!(intent.as_deref(), Some(request.criteria.as_str()));
        assert_eq!(input, Value::String(request.content.clone()));
    }

    #[test]
    fn every_built_in_judges_input_without_context_has_no_null_and_fits_its_schema() {
        let mut failures = Vec::new();
        for (name, schema) in built_in_judges() {
            let payload = judge_input_payload(&properties(&schema), &request(None), &name);
            let nulls = nulls(&payload);
            if !nulls.is_empty() {
                failures.push(format!("{name}: null for {nulls:?}"));
            }
            if STARTED_WITH_THEIR_OWN_CONTEXT.contains(&name.as_str()) {
                continue;
            }
            let errors = complaints(&schema, &Value::Object(payload));
            if !errors.is_empty() {
                failures.push(format!("{name}: {}", errors.join("; ")));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn every_built_in_judges_input_with_its_context_fits_its_schema() {
        let mut failures = Vec::new();
        for (name, schema) in built_in_judges() {
            let props = properties(&schema);
            let context: serde_json::Map<String, Value> = props
                .iter()
                .filter(|(k, _)| !FROM_THE_REQUEST.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), sample(v)))
                .collect();
            let payload =
                judge_input_payload(&props, &request(Some(Value::Object(context))), &name);
            let errors = complaints(&schema, &Value::Object(payload));
            if !errors.is_empty() {
                failures.push(format!("{name}: {}", errors.join("; ")));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `aegis.workflow.create`'s own request, as an MCP client's call makes
    /// it: its context names no worker mounts, artifacts or tool history.
    #[test]
    fn workflow_creates_request_fits_code_quality_judge() {
        let judges = built_in_judges();
        let (_, schema) = judges
            .iter()
            .find(|(n, _)| n == "code-quality-judge")
            .expect("code-quality-judge");
        let context = json!({
            "validation_context": "workflow_create",
            "workflow_name": "triage",
            "state_count": 2,
            "force": false,
            "task_context": "",
            "iteration_number": 1,
            "tool_audit_history": [],
        });
        let payload = judge_input_payload(
            &properties(schema),
            &request(Some(context)),
            "code-quality-judge",
        );
        assert_eq!(nulls(&payload), Vec::<String>::new());
        let errors = complaints(schema, &Value::Object(payload));
        assert!(errors.is_empty(), "{}", errors.join("; "));
    }

    /// The judges of `aegis.workflow.create` are told what the manifest's
    /// author was asked for, apart from what they score it for. A judge whose
    /// `task` was the criteria read "evaluate this manifest" as the author's
    /// task, and scored a sound manifest 0.0 for being a manifest (zaru
    /// ITEM-2065).
    #[test]
    fn workflow_creates_judges_are_told_the_authors_task_apart_from_their_criteria() {
        let judges = built_in_judges();
        let manifest = "apiVersion: 100monkeys.ai/v1\nkind: Workflow\n";
        for judge in ["code-quality-judge", "workflow-generator-judge"] {
            let (_, schema) = judges.iter().find(|(n, _)| n == judge).expect(judge);
            for (task_context, authors_task) in [
                ("", "Write an AEGIS workflow manifest."),
                (
                    "Back up the database.",
                    "Write an AEGIS workflow manifest for this request:\nBack up the database.",
                ),
            ] {
                let request = super::workflow_manifest_judging(
                    manifest,
                    task_context,
                    json!({ "task_context": task_context }),
                );
                let payload = judge_input_payload(&properties(schema), &request, judge);
                assert_eq!(payload.get("task"), Some(&json!(authors_task)), "{judge}");
                assert_eq!(
                    payload["criteria"],
                    json!(super::WORKFLOW_MANIFEST_CRITERIA),
                    "{judge}"
                );
                assert_ne!(payload["task"], payload["criteria"], "{judge}");
                let errors = complaints(schema, &Value::Object(payload));
                assert!(errors.is_empty(), "{judge}: {}", errors.join("; "));
            }
        }
    }

    /// A request that names no author's task hands a judge its criteria as
    /// the task too: a workflow's validator state sends its task there.
    #[test]
    fn a_request_naming_no_authors_task_hands_its_criteria_as_the_task() {
        let judges = built_in_judges();
        let (_, schema) = judges
            .iter()
            .find(|(n, _)| n == "code-quality-judge")
            .expect("code-quality-judge");
        let payload =
            judge_input_payload(&properties(schema), &request(None), "code-quality-judge");
        assert_eq!(payload["task"], json!("Evaluate this workflow manifest."));
        assert_eq!(
            payload["criteria"],
            json!("Evaluate this workflow manifest.")
        );
    }

    /// A verdict names the execution of the judge that gave it, and an answer
    /// that refuses on the judges carries each one's reasoning, signals and
    /// execution: a score alone tells nobody what to change (zaru ITEM-2065).
    #[test]
    fn a_refusal_carries_each_judges_reasoning_signals_and_execution() {
        use crate::domain::validation::{GradientResult, MultiJudgeConsensus, ValidationSignal};
        let judge = super::AgentId(uuid::Uuid::from_u128(1));
        let execution = super::ExecutionId(uuid::Uuid::from_u128(2));
        let verdict = super::named_by_its_execution(
            GradientResult {
                score: 0.0,
                confidence: 0.97,
                reasoning: "The START state has no transitions.".to_string(),
                signals: vec![ValidationSignal {
                    category: "correctness".to_string(),
                    score: 0.0,
                    message: "COPY is unreachable".to_string(),
                }],
                metadata: Default::default(),
            },
            execution,
        );
        assert_eq!(
            verdict.metadata.get(super::JUDGE_EXECUTION_ID),
            Some(&json!(execution.to_string()))
        );
        let consensus = MultiJudgeConsensus {
            final_score: 0.0,
            consensus_confidence: 0.97,
            individual_results: vec![(judge, verdict)],
            strategy: "weighted_average".to_string(),
            metadata: Default::default(),
        };
        assert_eq!(
            super::judges_own_verdicts(&consensus),
            json!([{
                "judge_agent_id": judge.0.to_string(),
                "score": 0.0,
                "confidence": 0.97,
                "reasoning": "The START state has no transitions.",
                "signals": [{
                    "category": "correctness",
                    "score": 0.0,
                    "message": "COPY is unreachable",
                }],
                "execution_id": execution.to_string(),
            }])
        );
    }

    fn context(output: &str, worker_mounts: Vec<String>) -> ValidationContext {
        ValidationContext {
            task: "Write the report.".to_string(),
            output: output.to_string(),
            exit_code: 0,
            stderr: String::new(),
            worker_mounts,
            policy_violations: Vec::new(),
            tool_trajectory: Vec::new(),
        }
    }

    /// The semantic and multi-judge validators most often name
    /// code-quality-judge; their inputs fit it with and without mounts, and
    /// with a plain or a JSON output, and carry no null.
    #[test]
    fn the_semantic_and_multi_judge_inputs_fit_code_quality_judge() {
        let judges = built_in_judges();
        let (_, schema) = judges
            .iter()
            .find(|(n, _)| n == "code-quality-judge")
            .expect("code-quality-judge");
        let mut failures = Vec::new();
        for output in ["Done: the report is written.", r#"{"report": "written"}"#] {
            for mounts in [Vec::new(), vec!["/workspace".to_string()]] {
                let ctx = context(output, mounts.clone());
                for (which, input) in [
                    (
                        "semantic",
                        semantic_judge_input(&ctx, "Is it correct?", None, &[], &[], Some(schema)),
                    ),
                    (
                        "multi",
                        multi_judge_input(&ctx, "Is it correct?", &[], Some(schema)),
                    ),
                ] {
                    let object = input.as_object().cloned().unwrap_or_default();
                    let nulls = nulls(&object);
                    if !nulls.is_empty() {
                        failures.push(format!(
                            "{which} ({output}, {mounts:?}): null for {nulls:?}"
                        ));
                    }
                    let errors = complaints(schema, &input);
                    if !errors.is_empty() {
                        failures.push(format!(
                            "{which} ({output}, {mounts:?}): {}",
                            errors.join("; ")
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The judges of generated agents and workflows.
    const GENERATOR_JUDGES: [&str; 2] = ["agent-generator-judge", "workflow-generator-judge"];

    /// The instruction of a built-in judge's template.
    fn instruction_of(judge: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../cli/templates/agents")
            .join(format!("{judge}.yaml"));
        let text = std::fs::read_to_string(path).expect("a judge template");
        let manifest: Value = serde_yaml::from_str(&text).expect("a judge template parses");
        manifest["spec"]["task"]["instruction"]
            .as_str()
            .expect("a judge has an instruction")
            .to_string()
    }

    /// The judges of generated agents and workflows ask for what the semantic
    /// and multi-judge validators send: both inputs fit their schemas, and
    /// carry no null.
    #[test]
    fn the_semantic_and_multi_judge_inputs_fit_the_generator_judges() {
        let judges = built_in_judges();
        let steps = [crate::domain::execution::TrajectoryStep {
            tool_name: "aegis.schema.validate".to_string(),
            arguments_json: "{}".to_string(),
            status: "completed".to_string(),
            result_json: Some(r#"{"valid": true}"#.to_string()),
            error: None,
        }];
        let mut failures = Vec::new();
        for judge in GENERATOR_JUDGES {
            let (_, schema) = judges.iter().find(|(n, _)| n == judge).expect(judge);
            for output in ["Done: it is registered.", r#"{"created": []}"#] {
                let ctx = context(output, vec!["/workspace".to_string()]);
                let evidence = serde_json::from_str(output).ok();
                for (which, input) in [
                    (
                        "semantic",
                        semantic_judge_input(
                            &ctx,
                            "Is it deployable?",
                            evidence,
                            &steps,
                            &[],
                            Some(schema),
                        ),
                    ),
                    (
                        "multi",
                        multi_judge_input(&ctx, "Is it deployable?", &[], Some(schema)),
                    ),
                ] {
                    let nulls = nulls(&input.as_object().cloned().unwrap_or_default());
                    if !nulls.is_empty() {
                        failures.push(format!("{judge}, {which} ({output}): null for {nulls:?}"));
                    }
                    let errors = complaints(schema, &input);
                    if !errors.is_empty() {
                        failures.push(format!(
                            "{judge}, {which} ({output}): {}",
                            errors.join("; ")
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A generator judge declares no field the semantic validator never
    /// sends, and its instruction names each field it declares, so it looks
    /// for what its input has.
    #[test]
    fn the_generator_judges_name_only_fields_they_are_sent() {
        let judges = built_in_judges();
        let mut failures = Vec::new();
        for judge in GENERATOR_JUDGES {
            let (_, schema) = judges.iter().find(|(n, _)| n == judge).expect(judge);
            let instruction = instruction_of(judge);
            let sent = semantic_judge_input(
                &context(r#"{"created": []}"#, Vec::new()),
                "Is it deployable?",
                Some(json!({ "created": [] })),
                &[],
                &[],
                Some(schema),
            );
            for field in properties(schema).keys() {
                if sent.get(field).is_none() {
                    failures.push(format!("{judge} declares {field}, which is never sent"));
                }
                if !instruction.contains(&format!("`{field}`")) {
                    failures.push(format!("{judge}'s instruction does not name `{field}`"));
                }
            }
            for field in ["task", "output", "tool_audit_history"] {
                if schema["properties"].get(field).is_none() {
                    failures.push(format!("{judge} does not declare {field}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `aegis.workflow.create` hands its judges the tool history as an object
    /// whose `tool_calls` lists the calls, where the semantic validator sends
    /// a list. Its judges start at the top level, where the input is checked
    /// against the schema, so the schema takes both.
    #[test]
    fn workflow_creates_tool_history_reaches_the_workflow_generator_judge() {
        let judges = built_in_judges();
        let judge = "workflow-generator-judge";
        let (_, schema) = judges.iter().find(|(n, _)| n == judge).expect(judge);
        let history = json!({
            "available": true,
            "iteration_number": 1,
            "tool_calls": [{ "tool_name": "aegis.workflow.validate", "status": "completed" }],
        });
        let request = super::workflow_manifest_judging(
            "apiVersion: 100monkeys.ai/v1\nkind: Workflow\n",
            "Back up the database.",
            json!({ "tool_audit_history": history }),
        );
        let payload = judge_input_payload(&properties(schema), &request, judge);
        assert_eq!(payload.get("tool_audit_history"), Some(&history));
        let errors = complaints(schema, &Value::Object(payload));
        assert!(errors.is_empty(), "{}", errors.join("; "));
    }

    /// A judge of a customer's own that names the generated content or the
    /// author's objective is handed them under those names.
    #[test]
    fn a_judge_naming_the_generated_content_and_the_objective_gets_them() {
        let schema = json!({
            "type": "object",
            "properties": {
                "generated_manifest": { "type": "string" },
                "generated_workflow": { "type": "string" },
                "user_objective": { "type": "string" }
            }
        });
        let request = request(Some(json!({ "authors_task": "Write it." })));
        let payload = judge_input_payload(&properties(&schema), &request, "my-judge");
        assert_eq!(
            Value::Object(payload),
            json!({
                "generated_manifest": request.content,
                "generated_workflow": request.content,
                "user_objective": "Write it."
            })
        );
    }

    /// The built-in judges of the outer loop name what the judged try left:
    /// its exit code, its stderr and the tools refused to it (ADR-049 D1). A
    /// judge is sent only those its schema names.
    #[test]
    fn the_built_in_outer_judges_name_the_exit_code_stderr_and_refused_tools() {
        let judges = built_in_judges();
        let mut missing = Vec::new();
        for judge in [
            "agent-generator-judge",
            "code-quality-judge",
            "workflow-generator-judge",
        ] {
            let (_, schema) = judges.iter().find(|(n, _)| n == judge).expect(judge);
            for (field, kind) in [
                ("exit_code", "integer"),
                ("stderr", "string"),
                ("policy_violations", "array"),
            ] {
                if schema["properties"][field]["type"] != kind {
                    missing.push(format!("{judge}: {field} as {kind}"));
                }
            }
        }
        assert!(missing.is_empty(), "not declared: {}", missing.join(", "));
    }

    /// A judge that cannot start is named with the start's own sentence.
    #[test]
    fn a_judge_that_cannot_start_is_named_with_its_start_error() {
        let refused = crate::domain::execution::ExecutionError::InvalidExecutionInput(
            "Input validation failed: value is not of type \"object\"".to_string(),
        );
        let error = judge_could_not_start("code-quality-judge", ExecutionId::new(), refused.into());
        assert_eq!(
            format!("{error:#}"),
            "judge code-quality-judge could not start: Input validation failed: value is not of \
             type \"object\""
        );
    }

    /// A start that failed through a fault of the platform is told by its
    /// request id, by the judge that could not start and in a shortfall.
    #[test]
    fn a_judge_stopped_by_the_platform_is_told_by_a_request_id() {
        let fault = || anyhow::anyhow!("error returned from database: pool-7f");
        let parent = ExecutionId::new();
        for said in [
            judge_could_not_start("code-quality-judge", parent, fault()).to_string(),
            judge_failure_of(parent, &fault()),
        ] {
            assert!(said.contains("report request id "), "{said}");
            assert!(!said.contains("pool-7f"), "{said}");
        }
        let named = ValidationStopped("Judge 'j' timed out after 2 seconds".to_string());
        assert_eq!(
            judge_failure_of(parent, &named.into()),
            "Judge 'j' timed out after 2 seconds"
        );
    }

    /// A shortfall of judges names each judge's failure after the count, not
    /// the count alone.
    #[test]
    fn a_shortfall_names_each_judges_failure() {
        let message = judges_shortfall(
            "Insufficient judges succeeded",
            0,
            1,
            1,
            &[
                "judge code-quality-judge could not start: Input validation failed".to_string(),
                String::new(),
            ],
        );
        assert_eq!(
            message,
            "Insufficient judges succeeded: 0 of 1 required (total: 1): judge code-quality-judge \
             could not start: Input validation failed"
        );
    }
}
