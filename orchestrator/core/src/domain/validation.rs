// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Gradient Validation Domain (BC-4, ADR-017)
//!
//! Implements the Gradient Validation System: instead of binary pass/fail,
//! agent outputs are scored on a continuous `0.0 – 1.0` scale allowing ranking,
//! threshold-based acceptance, and multi-judge consensus.
//!
//! ## Key Concepts
//!
//! | Type | Description |
//! |------|-------------|
//! | `ValidationScore` | `f64` between 0.0 (reject) and 1.0 (perfect) |
//! | `ValidationResult` | Score + confidence + optional judge breakdown |
//! | `ValidationConfig` | Threshold + validators declared in agent manifest |
//!
//! ## Judge Agent Integration
//!
//! Judge agents (ADR-016) produce `ValidationResult`s that feed into this
//! module. Multiple judges’ scores are aggregated via weighted average
//! (consensus) to produce the final gradient score for an iteration.
//!
//! See ADR-016 (Agent-as-Judge Pattern), ADR-017 (Gradient Validation System),
//! AGENTS.md §Gradient Validation Domain.

use crate::domain::agent::AgentId;
use crate::domain::tenant_schema::{check_tenant_value, Unmet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use thiserror::Error;

/// Score between 0.0 and 1.0 representing confidence/quality
pub type ValidationScore = f64;

/// Result from a single judge's assessment.
///
/// # The judge verdict contract, as read (ADR-016, ADR-017)
///
/// A judge agent is any agent, a tenant's own included, so the orchestrator
/// reads its verdict by what it carries rather than by one exact field set.
/// `Deserialize` is hand-written to that contract:
///
/// - `score` is required: a number from 0.0 to 1.0. A verdict without one, or
///   with one out of range, is refused.
/// - `confidence`, when absent or null, reads as [`ABSENT_CONFIDENCE`]
///   (ADR-017's `confidence.unwrap_or(0.8)`); when present it is a number from
///   0.0 to 1.0.
/// - `reasoning`, when absent, reads from `feedback`, then `message`, when
///   either is a string, else as an empty string.
/// - `signals`, when absent, reads from a `dimensions` map: each entry whose
///   value is a number, or an object with a numeric `score`, becomes a signal
///   named for its key.
/// - Every other top-level field is kept in `metadata`, beside the verdict's
///   own `metadata` object when it has one.
///
/// The canonical shape (`score`, `confidence`, `reasoning`, `signals`,
/// `metadata`) round-trips unchanged.
#[derive(Debug, Clone, Serialize)]
pub struct GradientResult {
    /// The score assigned by the judge (0.0 - 1.0)
    pub score: ValidationScore,

    /// How confident the judge is in their own assessment (0.0 - 1.0)
    pub confidence: f64,

    /// Textual explanation of why this score was given
    pub reasoning: String,

    /// Specific signals identified (e.g., "syntax_error", "security_risk")
    pub signals: Vec<ValidationSignal>,

    /// Extensible metadata for future enhancements
    pub metadata: HashMap<String, Value>,
}

/// The confidence a verdict that states none reads as: ADR-017's
/// `SemanticGradientValidator` reads `judge_output.confidence.unwrap_or(0.8)`.
pub const ABSENT_CONFIDENCE: f64 = 0.8;

impl<'de> Deserialize<'de> for GradientResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        GradientResult::from_verdict_value(value).map_err(serde::de::Error::custom)
    }
}

impl GradientResult {
    /// Read a judge's verdict from a JSON value by the contract on
    /// [`GradientResult`]. The error is the sentence a reader needs: what the
    /// verdict lacked.
    pub fn from_verdict_value(value: Value) -> Result<Self, String> {
        let Value::Object(mut fields) = value else {
            return Err(format!(
                "the verdict is not a JSON object (it is {})",
                json_kind(&value)
            ));
        };

        let score = match fields.remove("score") {
            None | Some(Value::Null) => return Err("the verdict has no score".to_string()),
            Some(v) => unit_interval("score", &v)?,
        };
        let confidence = match fields.remove("confidence") {
            None | Some(Value::Null) => ABSENT_CONFIDENCE,
            Some(v) => unit_interval("confidence", &v)?,
        };
        let reasoning = match fields.remove("reasoning") {
            Some(Value::String(s)) => s,
            _ => ["feedback", "message"]
                .iter()
                .find_map(|k| fields.get(*k).and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default(),
        };

        let mut metadata: HashMap<String, Value> = match fields.remove("metadata") {
            Some(Value::Object(m)) => m.into_iter().collect(),
            Some(Value::Null) | None => HashMap::new(),
            Some(other) => HashMap::from([("metadata".to_string(), other)]),
        };

        let signals = match fields.remove("signals") {
            Some(Value::Null) | None => fields
                .get("dimensions")
                .map(signals_from_dimensions)
                .unwrap_or_default(),
            Some(raw) => match serde_json::from_value::<Vec<ValidationSignal>>(raw.clone()) {
                Ok(signals) => signals,
                Err(_) => {
                    metadata.insert("signals".to_string(), raw);
                    Vec::new()
                }
            },
        };

        metadata.extend(fields);

        Ok(GradientResult {
            score,
            confidence,
            reasoning,
            signals,
            metadata,
        })
    }
}

fn unit_interval(name: &str, value: &Value) -> Result<f64, String> {
    let n = value
        .as_f64()
        .ok_or_else(|| format!("the verdict's {name} is not a number (it is {value})"))?;
    if !(0.0..=1.0).contains(&n) {
        return Err(format!("the verdict's {name} {n} is outside 0.0 to 1.0"));
    }
    Ok(n)
}

fn signals_from_dimensions(dimensions: &Value) -> Vec<ValidationSignal> {
    let Value::Object(map) = dimensions else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, v)| {
            let (score, message) = match v {
                Value::Object(o) => (
                    o.get("score")?.as_f64()?,
                    ["message", "feedback", "reasoning"]
                        .iter()
                        .find_map(|k| o.get(*k).and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string(),
                ),
                other => (other.as_f64()?, String::new()),
            };
            Some(ValidationSignal {
                category: name.clone(),
                score,
                message,
            })
        })
        .collect()
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// A judge agent that gave no verdict: its output cannot be read as one (not
/// JSON, or JSON without a usable score), or it was not run at all. It is not
/// the worker's fault, so it names the judge, and quotes what the judge wrote
/// when it ran.
#[derive(Debug, Clone)]
pub struct JudgeFault {
    /// The judge agent's name.
    pub judge_agent: String,
    /// Whether the judge ran. One that did not has no output.
    pub ran: bool,
    /// Why the verdict could not be read, or why the judge was not run.
    pub reason: String,
    /// The judge's last output, as written.
    pub output: String,
}

impl std::fmt::Display for JudgeFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            judge_agent,
            ran,
            reason,
            output,
        } = self;
        if *ran {
            write!(
                f,
                "judge fault: judge agent '{judge_agent}' returned a verdict the orchestrator \
                 cannot read ({reason}); its output was: {output}"
            )
        } else {
            write!(f, "Judge '{judge_agent}' was not run: {reason}")
        }
    }
}

impl std::error::Error for JudgeFault {}

/// A validation that was not carried out, in a sentence of our own: a judge
/// that ran out of time, failed or does not exist, or a validator its manifest
/// declares wrongly. Any other error of a validation is a fault of the
/// platform, whose words no run is told.
#[derive(Debug, Clone, Error)]
#[error("{0}")]
pub struct ValidationStopped(pub String);

impl ValidationStopped {
    /// The one `error` is or carries.
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.chain().find_map(|cause| cause.downcast_ref::<Self>())
    }
}

/// Read a judge agent's final output as a verdict (ADR-016, ADR-017).
///
/// The verdict is the first fenced block when the output has one, else the
/// whole output; it is read by the contract on [`GradientResult`]. Anything
/// that cannot be read is a [`JudgeFault`] naming `judge_agent`.
pub fn read_judge_verdict(judge_agent: &str, output: &str) -> Result<GradientResult, JudgeFault> {
    let fault = |reason: String| JudgeFault {
        judge_agent: judge_agent.to_string(),
        ran: true,
        reason,
        output: output.to_string(),
    };
    let candidate = extract_json_from_text(output).unwrap_or_else(|| output.trim().to_string());
    let value: Value = serde_json::from_str(&candidate)
        .map_err(|e| fault(format!("the output is not JSON: {e}")))?;
    GradientResult::from_verdict_value(value).map_err(fault)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationSignal {
    pub category: String,
    pub score: f64,
    pub message: String,
}

/// Aggregated result from multiple judges
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiJudgeConsensus {
    /// The final aggregated score
    pub final_score: ValidationScore,

    /// Agreement level among judges (0.0 - 1.0)
    /// High variance = low consensus confidence
    pub consensus_confidence: f64,

    /// Individual assessments from each judge
    pub individual_results: Vec<(AgentId, GradientResult)>,

    /// Strategy used to reach consensus (e.g., "average", "weighted", "strict")
    pub strategy: String,

    /// Extensible metadata for future enhancements
    #[serde(default)]
    pub metadata: HashMap<String, Value>,
}

#[derive(Debug, Error)]
pub enum ValidationError {
    #[error("Validation execution failed: {0}")]
    Execution(String),
    #[error("Consensus could not be reached: {0}")]
    NoConsensus(String),
    #[error("Invalid validation request: {0}")]
    InvalidRequest(String),
}

/// Request sent to a validator
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationRequest {
    pub content: String,
    pub criteria: String,
    pub context: Option<serde_json::Value>,
}

// ── Validation Results (moved here from execution.rs — belong to validation domain) ──

/// All validation results collected for a single iteration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ValidationResults {
    pub system: Option<SystemValidationResult>,
    pub output: Option<OutputValidationResult>,
    pub semantic: Option<SemanticValidationResult>,
    /// The result of every validator that ran, in the order they ran; the last
    /// one is the validator that rejected the output, when one did. An
    /// iteration stored before every result was kept holds only the last, under
    /// `gradient`, and is read with that one.
    #[serde(
        default,
        alias = "gradient",
        deserialize_with = "one_or_every_gradient"
    )]
    pub gradients: Vec<GradientResult>,
    pub consensus: Option<MultiJudgeConsensus>,
    /// Whether a validator stopped the validation with an error, or the
    /// execution's time limit passed while one was at work. The results are
    /// then those of the validators before it, and no verdict on the
    /// iteration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

impl ValidationResults {
    /// The result of the last validator that ran, which speaks for the whole
    /// validation; none when it was stopped.
    pub fn last_gradient(&self) -> Option<&GradientResult> {
        if self.stopped {
            return None;
        }
        self.gradients.last()
    }
}

/// Read a stored list of results, or the one result or null that iterations
/// stored before the list hold.
fn one_or_every_gradient<'de, D>(deserializer: D) -> Result<Vec<GradientResult>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let stored = match Value::deserialize(deserializer)? {
        Value::Null => Vec::new(),
        Value::Array(every) => every,
        one => vec![one],
    };
    stored
        .into_iter()
        .map(|value| GradientResult::from_verdict_value(value).map_err(serde::de::Error::custom))
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemValidationResult {
    pub success: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputValidationResult {
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticValidationResult {
    pub success: bool,
    pub score: f64,
    pub reasoning: String,
}

// ── GradientValidator Trait & Concrete Validators (ADR-017) ──────────────────

/// Context passed to each gradient validator for a single iteration.
#[derive(Debug, Clone)]
pub struct ValidationContext {
    /// Original agent intent (for semantic evaluation context).
    pub task: String,
    /// Iteration stdout.
    pub output: String,
    /// Process exit code from the iteration.
    pub exit_code: i64,
    /// Iteration stderr (joined log lines).
    pub stderr: String,
    /// Mounted worker paths visible to judges (canonical `/workspace...` roots).
    pub worker_mounts: Vec<String>,
    /// Tool names that were blocked by policy during this iteration.
    pub policy_violations: Vec<String>,
    /// Live tool trajectory from the inner loop — threaded directly to avoid a
    /// DB fetch race where `store_iteration_trajectory` may not yet be visible
    /// when the judge reads the execution record.
    pub tool_trajectory: Vec<crate::domain::execution::TrajectoryStep>,
}

/// Extract the first JSON value from `text`, stripping markdown code fences.
///
/// Handles all common LLM fence patterns (case-insensitive language tags,
/// extra backticks, leading/trailing prose). Returns the trimmed interior,
/// or `None` if no fence block is found.
pub fn extract_json_from_text(text: &str) -> Option<String> {
    // Find the opening ``` (3+ backticks)
    let fence_start = text.find("```")?;
    let after_backticks = fence_start + 3;

    // Skip any additional backticks (e.g. ```` or `````)
    let rest = &text[after_backticks..];
    let extra_backticks = rest.len() - rest.trim_start_matches('`').len();
    let after_all_backticks = after_backticks + extra_backticks;

    // Skip optional language tag + whitespace up to (and including) the first newline.
    let nl_offset = text[after_all_backticks..].find('\n')?;
    let content_start = after_all_backticks + nl_offset + 1;

    // Find the closing ``` fence
    let closing_fence = text[content_start..].find("```")?;
    let content = &text[content_start..content_start + closing_fence];
    Some(content.trim().to_string())
}

/// Domain trait for gradient validators (ADR-017).
///
/// Each validator receives a [`ValidationContext`] and produces a [`GradientResult`].
/// Deterministic validators (`System`, `Output`) always have `confidence = 1.0`.
/// Semantic validators may return lower confidence when the LLM is uncertain.
#[async_trait::async_trait]
pub trait GradientValidator: Send + Sync {
    async fn validate(&self, ctx: &ValidationContext) -> anyhow::Result<GradientResult>;
}

/// Validates iteration output based on process exit code and stderr (ADR-017).
///
/// Score calculation:
/// - `exit_code == expected_exit_code` → exit_score = 1.0; any other code → 0.0
/// - `stderr` empty or `allow_stderr` → stderr_score = 1.0; else 0.5
/// - final = `exit_score * 0.7 + stderr_score * 0.3`
/// - If `must_succeed && exit_code != expected_exit_code` → score forced to 0.0
///   regardless of weights
pub struct SystemGradientValidator {
    pub must_succeed: bool,
    pub allow_stderr: bool,
    /// The exit code a successful try ends with: 0 unless a manifest's
    /// `- type: exit_code` validator sets `expected`.
    pub expected_exit_code: i64,
}

impl SystemGradientValidator {
    /// A validator expecting exit code 0.
    pub fn new(must_succeed: bool, allow_stderr: bool) -> Self {
        Self {
            must_succeed,
            allow_stderr,
            expected_exit_code: 0,
        }
    }

    /// The same validator expecting `expected` in place of 0.
    pub fn with_expected_exit_code(mut self, expected: i32) -> Self {
        self.expected_exit_code = i64::from(expected);
        self
    }
}

#[async_trait::async_trait]
impl GradientValidator for SystemGradientValidator {
    async fn validate(&self, ctx: &ValidationContext) -> anyhow::Result<GradientResult> {
        const EXIT_CODE_WEIGHT: f64 = 0.7;
        const STDERR_WEIGHT: f64 = 0.3;

        let exit_code_expected = ctx.exit_code == self.expected_exit_code;
        let exit_score = if exit_code_expected { 1.0 } else { 0.0 };
        let stderr_score = if ctx.stderr.is_empty() || self.allow_stderr {
            1.0
        } else {
            0.5
        };

        let weighted_score = exit_score * EXIT_CODE_WEIGHT + stderr_score * STDERR_WEIGHT;
        let must_succeed_violated = self.must_succeed && !exit_code_expected;
        let score = if must_succeed_violated {
            0.0
        } else {
            weighted_score
        };

        let mut signals = Vec::new();
        if !exit_code_expected {
            signals.push(ValidationSignal {
                category: "exit_code".to_string(),
                score: 0.0,
                message: format!(
                    "Process exited with code {}, expected {}",
                    ctx.exit_code, self.expected_exit_code
                ),
            });
        }
        if !ctx.stderr.is_empty() && !self.allow_stderr {
            signals.push(ValidationSignal {
                category: "stderr".to_string(),
                score: 0.5,
                message: format!("Stderr output present ({} bytes)", ctx.stderr.len()),
            });
        }

        let reasoning = format!(
            "Exit code: {} ({}), stderr: {} bytes{}",
            ctx.exit_code,
            if exit_code_expected {
                "success"
            } else {
                "failure"
            },
            ctx.stderr.len(),
            if must_succeed_violated {
                " — must_succeed constraint violated"
            } else {
                ""
            },
        );

        Ok(GradientResult {
            score,
            confidence: 1.0,
            reasoning,
            signals,
            metadata: HashMap::new(),
        })
    }
}

/// Validates iteration output against a declared format, JSON schema, and/or regex (ADR-017).
///
/// All checks are deterministic (`confidence = 1.0`). Checks run in order:
/// format → schema → regex. The first failing check short-circuits and returns score 0.0.
pub struct OutputGradientValidator {
    pub format: String,
    pub schema: Option<serde_json::Value>,
    pub regex_pattern: Option<String>,
}

impl OutputGradientValidator {
    pub fn new(
        format: String,
        schema: Option<serde_json::Value>,
        regex_pattern: Option<String>,
    ) -> Self {
        Self {
            format,
            schema,
            regex_pattern,
        }
    }

    /// Strip the first markdown code fence from `text`, returning the interior content.
    /// Returns `None` when no fence is found; callers should fall back to the original text.
    ///
    /// Handles all common LLM fence patterns:
    /// - ` ```json\n{...}\n``` `  (standard, case-insensitive language tag)
    /// - ` ``` json\n{...}\n``` ` (space before language tag)
    /// - ` ```\n{...}\n``` `      (no language tag)
    /// - Leading/trailing text outside the fence is ignored.
    ///
    /// LLMs commonly wrap structured output in fences even when instructed to emit raw JSON.
    /// Stripping here keeps `OutputGradientValidator` compatible with both raw and fenced output.
    fn strip_code_fence(text: &str) -> Option<String> {
        // Find the opening ``` (3+ backticks)
        let fence_start = text.find("```")?;
        let after_backticks = fence_start + 3;

        // Skip any additional backticks (e.g. ```` or `````)
        let rest = &text[after_backticks..];
        let extra_backticks = rest.len() - rest.trim_start_matches('`').len();
        let after_all_backticks = after_backticks + extra_backticks;

        // Skip optional language tag + whitespace up to (and including) the first newline.
        // The language tag is everything between the backticks and the first newline.
        // No newline after the opening fence means no valid fence block.
        let nl_offset = text[after_all_backticks..].find('\n')?;
        let content_start = after_all_backticks + nl_offset + 1;

        // Find the closing ``` fence
        let closing_fence = text[content_start..].find("```")?;
        let content = &text[content_start..content_start + closing_fence];
        Some(content.trim().to_string())
    }
}

#[async_trait::async_trait]
impl GradientValidator for OutputGradientValidator {
    async fn validate(&self, ctx: &ValidationContext) -> anyhow::Result<GradientResult> {
        self.check(&ctx.output)
    }
}

impl OutputGradientValidator {
    /// Every check of `output`, on the calling thread. The schema and the
    /// pattern are a tenant's, so a server runs it apart from the threads that
    /// serve everybody (`application::work_apart`).
    pub fn check(&self, output: &str) -> anyhow::Result<GradientResult> {
        // Step 1: Format check
        let parsed_value: Option<serde_json::Value> = match self.format.to_lowercase().as_str() {
            "json" => {
                // Strip markdown fences before parsing — LLMs often emit ```json…``` wrappers.
                let stripped = Self::strip_code_fence(output);
                let to_parse = stripped.as_deref().unwrap_or(output);
                match serde_json::from_str::<serde_json::Value>(to_parse) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return Ok(GradientResult {
                            score: 0.0,
                            confidence: 1.0,
                            reasoning: format!("Output is not valid JSON: {e}"),
                            signals: vec![ValidationSignal {
                                category: "format".to_string(),
                                score: 0.0,
                                message: format!("JSON parse error: {e}"),
                            }],
                            metadata: HashMap::new(),
                        });
                    }
                }
            }
            "yaml" => match serde_yaml::from_str::<serde_json::Value>(output) {
                Ok(v) => Some(v),
                Err(e) => {
                    return Ok(GradientResult {
                        score: 0.0,
                        confidence: 1.0,
                        reasoning: format!("Output is not valid YAML: {e}"),
                        signals: vec![ValidationSignal {
                            category: "format".to_string(),
                            score: 0.0,
                            message: format!("YAML parse error: {e}"),
                        }],
                        metadata: HashMap::new(),
                    });
                }
            },
            _ => None, // Unknown format — skip format check
        };

        // Step 2: JSON Schema validation
        if let (Some(ref schema), Some(ref value)) = (&self.schema, &parsed_value) {
            // aegis-architecture ITEM-229: a manifest's schema is the tenant's;
            // local references only, nothing outside it fetched or read.
            let unmet = match check_tenant_value(schema, value) {
                Ok(()) => None,
                Err(Unmet::Value(why)) => Some(why),
                Err(Unmet::Schema(why)) => {
                    return Err(ValidationStopped(format!(
                        "Invalid JSON schema in manifest: {why}"
                    ))
                    .into());
                }
            };
            if let Some(why) = unmet {
                return Ok(GradientResult {
                    score: 0.0,
                    confidence: 1.0,
                    reasoning: format!("Output does not conform to declared schema: {why}"),
                    signals: vec![ValidationSignal {
                        category: "schema".to_string(),
                        score: 0.0,
                        message: why,
                    }],
                    metadata: HashMap::new(),
                });
            }
        }

        // Step 3: Regex match
        if let Some(ref pattern) = self.regex_pattern {
            let re = super::text_pattern::compile(pattern)
                .map_err(|e| ValidationStopped(format!("Invalid regex in manifest: {e}")))?;
            if !re.is_match(output) {
                return Ok(GradientResult {
                    score: 0.0,
                    confidence: 1.0,
                    reasoning: format!("Output does not match required pattern: {pattern}"),
                    signals: vec![ValidationSignal {
                        category: "regex".to_string(),
                        score: 0.0,
                        message: format!("Pattern '{pattern}' not matched in output"),
                    }],
                    metadata: HashMap::new(),
                });
            }
        }

        Ok(GradientResult {
            score: 1.0,
            confidence: 1.0,
            reasoning: "Output passed all format/schema/regex checks".to_string(),
            signals: vec![],
            metadata: HashMap::new(),
        })
    }
}

// ── ValidationPipeline (ADR-017) ──────────────────────────────────────────────

/// Tag for each entry in the pipeline, used to map `GradientResult`s to the
/// correct `ValidationResults` field.
pub enum ValidatorKind {
    System,
    Output,
    Semantic,
    MultiJudge,
}

/// One entry in the validation pipeline with its acceptance thresholds.
pub struct ValidatorEntry {
    pub kind: ValidatorKind,
    pub validator: Box<dyn GradientValidator>,
    /// Minimum score required for this entry to pass (0.0–1.0).
    pub min_score: f64,
    /// Minimum confidence required; scores with lower confidence are treated as fails.
    pub min_confidence: f64,
}

/// Result from running the full validation pipeline for one iteration.
#[derive(Debug)]
pub struct ValidationPipelineResult {
    /// Populated `ValidationResults` for persistence.
    pub results: ValidationResults,
    /// True when all enabled validators passed their thresholds.
    pub passed: bool,
    /// Human-readable reason for the first failure (if `!passed`).
    pub blocking_reason: Option<String>,
}

/// A pipeline that a validator stopped with an error, with what the validators
/// before it had found.
#[derive(Debug, Error)]
#[error("{error}")]
pub struct PipelineStopped {
    /// The results collected before the error; `stopped` is set on them.
    pub results: Box<ValidationResults>,
    /// The validator's error, as it gave it.
    #[source]
    pub error: anyhow::Error,
}

/// Ordered pipeline of gradient validators applied to each iteration output (ADR-017).
///
/// Constructed by the application layer factory from an agent's `ValidationConfig` and
/// passed to `Supervisor::run_loop`. Validators run sequentially in declaration order;
/// a failing entry short-circuits the rest.
///
/// If no `ValidationPipeline` is provided to the Supervisor, it returns on the
/// first runtime-success — the original behaviour.
pub struct ValidationPipeline {
    pub(crate) entries: Vec<ValidatorEntry>,
}

impl ValidationPipeline {
    /// Construct from already-built entries. Called by the application layer factory.
    pub fn new(entries: Vec<ValidatorEntry>) -> Self {
        Self { entries }
    }

    /// Run all validators in order. Short-circuits on the first blocking failure.
    ///
    /// Each entry's `min_score` and `min_confidence` are evaluated independently.
    /// A `MultiJudge` entry's individual results are stored in `GradientResult.metadata`
    /// and reconstructed into `ValidationResults.consensus`. A validator's error
    /// stops the pipeline and is answered with the results before it.
    pub async fn validate(
        &self,
        ctx: &ValidationContext,
    ) -> Result<ValidationPipelineResult, PipelineStopped> {
        self.validate_collecting(ctx, &mut ValidationResults::default())
            .await
    }

    /// [`Self::validate`], collecting into the caller's empty `results`. The
    /// answer takes them out again; when this future is dropped before it
    /// answers, they hold what the validators that finished had found.
    pub async fn validate_collecting(
        &self,
        ctx: &ValidationContext,
        results: &mut ValidationResults,
    ) -> Result<ValidationPipelineResult, PipelineStopped> {
        for entry in &self.entries {
            let result = match entry.validator.validate(ctx).await {
                Ok(result) => result,
                Err(error) => {
                    results.stopped = true;
                    return Err(PipelineStopped {
                        results: Box::new(std::mem::take(results)),
                        error,
                    });
                }
            };

            // Confidence gate: insufficient confidence is treated as a fail.
            let confidence_ok = result.confidence >= entry.min_confidence;
            let score_ok = result.score >= entry.min_score;
            let passed = score_ok && confidence_ok;

            let blocking_reason = if !confidence_ok {
                Some(format!(
                    "Validation confidence {:.2} below minimum {:.2}: {}",
                    result.confidence, entry.min_confidence, result.reasoning
                ))
            } else if !score_ok {
                Some(format!(
                    "Validation score {:.2} below minimum {:.2}: {}",
                    result.score, entry.min_score, result.reasoning
                ))
            } else {
                None
            };

            match entry.kind {
                ValidatorKind::System => {
                    results.system = Some(SystemValidationResult {
                        success: passed,
                        exit_code: ctx.exit_code as i32,
                        stdout: ctx.output.clone(),
                        stderr: ctx.stderr.clone(),
                    });
                }
                ValidatorKind::Output => {
                    results.output = Some(OutputValidationResult {
                        success: passed,
                        error: if passed {
                            None
                        } else {
                            Some(result.reasoning.clone())
                        },
                    });
                }
                ValidatorKind::Semantic | ValidatorKind::MultiJudge => {
                    // For MultiJudge, try to reconstruct the consensus struct from metadata.
                    if matches!(entry.kind, ValidatorKind::MultiJudge) {
                        if let Some(raw) = result.metadata.get("consensus") {
                            if let Ok(c) =
                                serde_json::from_value::<MultiJudgeConsensus>(raw.clone())
                            {
                                results.consensus = Some(c);
                            }
                        }
                    }
                    results.semantic = Some(SemanticValidationResult {
                        success: passed,
                        score: result.score,
                        reasoning: result.reasoning.clone(),
                    });
                }
            }
            results.gradients.push(result);

            if !passed {
                return Ok(ValidationPipelineResult {
                    results: std::mem::take(results),
                    passed: false,
                    blocking_reason,
                });
            }
        }

        Ok(ValidationPipelineResult {
            results: std::mem::take(results),
            passed: true,
            blocking_reason: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::agent::AgentId;
    use std::collections::HashMap;

    fn make_gradient_result(score: f64, confidence: f64) -> GradientResult {
        GradientResult {
            score,
            confidence,
            reasoning: "test".to_string(),
            signals: vec![],
            metadata: HashMap::new(),
        }
    }

    // ── GradientResult ────────────────────────────────────────────────────────

    #[test]
    fn test_gradient_result_serialization() {
        let result = make_gradient_result(0.85, 0.9);
        let json = serde_json::to_string(&result).unwrap();
        let deserialized: GradientResult = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.score, 0.85);
        assert_eq!(deserialized.confidence, 0.9);
    }

    #[test]
    fn test_gradient_result_with_signals() {
        let signal = ValidationSignal {
            category: "security".to_string(),
            score: 0.4,
            message: "potential SQL injection".to_string(),
        };
        let result = GradientResult {
            score: 0.4,
            confidence: 0.95,
            reasoning: "Found SQL injection risk".to_string(),
            signals: vec![signal],
            metadata: HashMap::new(),
        };
        assert_eq!(result.signals.len(), 1);
        assert_eq!(result.signals[0].category, "security");
    }

    #[test]
    fn test_gradient_result_with_metadata() {
        let mut result = make_gradient_result(0.7, 0.8);
        result
            .metadata
            .insert("judge_id".to_string(), serde_json::json!("judge-1"));
        assert_eq!(result.metadata.len(), 1);
    }

    // ── Reading a judge's verdict (regression: execution 9c5b304e) ────────────

    /// The shape `haiku-judge-agent` wrote for iteration 2 of execution 9c5b304e.
    const ITERATION_2_VERDICT: &str = r#"{"valid": true, "score": 1.0, "dimensions": {"accuracy": 1.0, "completeness": 0.9}, "feedback": "The triangulation is correct."}"#;

    #[test]
    fn verdict_without_confidence_or_reasoning_is_read() {
        let result = serde_json::from_str::<GradientResult>(ITERATION_2_VERDICT);
        let result = match result {
            Ok(r) => r,
            Err(e) => panic!("a verdict carrying a score was refused: {e}"),
        };
        assert_eq!(result.score, 1.0, "score is read as given");
        assert_eq!(
            result.confidence, ABSENT_CONFIDENCE,
            "absent confidence reads as the ADR-017 default"
        );
        assert_eq!(
            result.reasoning, "The triangulation is correct.",
            "absent reasoning reads from feedback"
        );
        let mut signals: Vec<(String, f64)> = result
            .signals
            .iter()
            .map(|s| (s.category.clone(), s.score))
            .collect();
        signals.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            signals,
            vec![
                ("accuracy".to_string(), 1.0),
                ("completeness".to_string(), 0.9)
            ],
            "a dimensions map of name to score reads as signals"
        );
        assert_eq!(
            result.metadata.get("valid"),
            Some(&serde_json::json!(true)),
            "unknown fields are kept in metadata"
        );
        assert!(result.metadata.contains_key("dimensions"));
        assert!(result.metadata.contains_key("feedback"));
    }

    #[test]
    fn verdict_reasoning_falls_back_to_message_then_empty() {
        let r: GradientResult =
            serde_json::from_str(r#"{"score": 0.5, "message": "meh"}"#).unwrap();
        assert_eq!(r.reasoning, "meh");
        let r: GradientResult = serde_json::from_str(r#"{"score": 0.5}"#).unwrap();
        assert_eq!(r.reasoning, "");
        let r: GradientResult =
            serde_json::from_str(r#"{"score": 0.5, "reasoning": "own", "feedback": "other"}"#)
                .unwrap();
        assert_eq!(r.reasoning, "own", "a stated reasoning wins over feedback");
    }

    #[test]
    fn verdict_score_is_required_and_bounded() {
        let e = serde_json::from_str::<GradientResult>(r#"{"valid": true}"#).unwrap_err();
        assert!(e.to_string().contains("no score"), "got: {e}");
        let e = serde_json::from_str::<GradientResult>(r#"{"score": 1.5}"#).unwrap_err();
        assert!(e.to_string().contains("outside 0.0 to 1.0"), "got: {e}");
        let e = serde_json::from_str::<GradientResult>(r#"{"score": -0.1}"#).unwrap_err();
        assert!(e.to_string().contains("outside 0.0 to 1.0"), "got: {e}");
        let e = serde_json::from_str::<GradientResult>(r#"{"score": "high"}"#).unwrap_err();
        assert!(e.to_string().contains("score"), "got: {e}");
        let e = serde_json::from_str::<GradientResult>(r#"{"score": 0.5, "confidence": 2.0}"#)
            .unwrap_err();
        assert!(e.to_string().contains("confidence"), "got: {e}");
        let e = serde_json::from_str::<GradientResult>(r#"[0.5]"#).unwrap_err();
        assert!(e.to_string().contains("JSON object"), "got: {e}");
    }

    #[test]
    fn canonical_verdict_round_trips_unchanged() {
        let canonical = GradientResult {
            score: 0.85,
            confidence: 0.9,
            reasoning: "fine".to_string(),
            signals: vec![ValidationSignal {
                category: "security".to_string(),
                score: 0.8,
                message: "ok".to_string(),
            }],
            metadata: HashMap::from([("judge".to_string(), serde_json::json!("j1"))]),
        };
        let json = serde_json::to_value(&canonical).unwrap();
        let back: GradientResult = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }

    #[test]
    fn read_judge_verdict_reads_fenced_and_bare_verdicts_and_names_the_judge_on_fault() {
        let fenced = format!("Verdict:\n```json\n{ITERATION_2_VERDICT}\n```");
        assert_eq!(read_judge_verdict("j", &fenced).unwrap().score, 1.0);
        assert_eq!(
            read_judge_verdict("j", ITERATION_2_VERDICT).unwrap().score,
            1.0
        );

        let fault = read_judge_verdict("haiku-judge-agent", "I think it is fine").unwrap_err();
        assert_eq!(fault.judge_agent, "haiku-judge-agent");
        assert_eq!(fault.output, "I think it is fine");
        let text = fault.to_string();
        assert!(
            text.contains("judge fault") && text.contains("haiku-judge-agent"),
            "got: {text}"
        );
    }

    // ── Every validator's score (ADR-017) ─────────────────────────────────────

    /// A validator that always answers the same score and confidence.
    struct Fixed(f64, f64);

    #[async_trait::async_trait]
    impl GradientValidator for Fixed {
        async fn validate(&self, _ctx: &ValidationContext) -> anyhow::Result<GradientResult> {
            Ok(make_gradient_result(self.0, self.1))
        }
    }

    fn entry(kind: ValidatorKind, score: f64, confidence: f64) -> ValidatorEntry {
        ValidatorEntry {
            kind,
            validator: Box::new(Fixed(score, confidence)),
            min_score: 0.7,
            min_confidence: 0.0,
        }
    }

    async fn run(entries: Vec<ValidatorEntry>) -> ValidationPipelineResult {
        let ctx = ValidationContext {
            task: "test".to_string(),
            output: "done".to_string(),
            exit_code: 0,
            stderr: String::new(),
            worker_mounts: vec![],
            policy_violations: vec![],
            tool_trajectory: vec![],
        };
        ValidationPipeline::new(entries)
            .validate(&ctx)
            .await
            .expect("the pipeline runs")
    }

    /// The score and confidence of each validator, as they are stored.
    fn stored_scores(results: &ValidationResults) -> Vec<(f64, f64)> {
        serde_json::to_value(results).unwrap()["gradients"]
            .as_array()
            .expect("the results hold a list of scores")
            .iter()
            .map(|g| {
                (
                    g["score"].as_f64().unwrap(),
                    g["confidence"].as_f64().unwrap(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn every_validators_score_is_kept_in_the_order_they_ran() {
        let result = run(vec![
            entry(ValidatorKind::System, 0.85, 1.0),
            entry(ValidatorKind::Output, 1.0, 0.95),
            entry(ValidatorKind::Semantic, 0.75, 0.6),
            entry(ValidatorKind::Semantic, 0.9, 0.7),
        ])
        .await;
        assert!(result.passed);
        assert_eq!(
            stored_scores(&result.results),
            vec![(0.85, 1.0), (1.0, 0.95), (0.75, 0.6), (0.9, 0.7)]
        );
    }

    #[tokio::test]
    async fn a_rejected_output_keeps_the_scores_up_to_the_one_that_rejected_it() {
        let result = run(vec![
            entry(ValidatorKind::System, 0.85, 1.0),
            entry(ValidatorKind::Semantic, 0.3, 0.9),
            entry(ValidatorKind::Semantic, 1.0, 1.0),
        ])
        .await;
        assert!(!result.passed);
        assert_eq!(
            stored_scores(&result.results),
            vec![(0.85, 1.0), (0.3, 0.9)],
            "the validator after the rejection did not run"
        );
    }

    /// An iteration stored before every score was kept holds one, or none,
    /// under `gradient`: it is read with the score it has.
    #[test]
    fn results_stored_with_one_score_are_read_with_it() {
        let stored = |gradient: Value| {
            serde_json::from_value::<ValidationResults>(serde_json::json!({
                "system": null,
                "output": null,
                "semantic": null,
                "gradient": gradient,
                "consensus": null,
            }))
            .expect("results stored before are read")
        };
        let one = stored(serde_json::to_value(make_gradient_result(0.85, 0.9)).unwrap());
        assert_eq!(stored_scores(&one), vec![(0.85, 0.9)]);
        assert!(stored_scores(&stored(Value::Null)).is_empty());
    }

    // ── MultiJudgeConsensus ───────────────────────────────────────────────────

    #[test]
    fn test_multi_judge_consensus_serialization() {
        let consensus = MultiJudgeConsensus {
            final_score: 0.88,
            consensus_confidence: 0.92,
            individual_results: vec![
                (AgentId::new(), make_gradient_result(0.9, 0.95)),
                (AgentId::new(), make_gradient_result(0.85, 0.88)),
            ],
            strategy: "weighted_average".to_string(),
            metadata: HashMap::new(),
        };
        let json = serde_json::to_string(&consensus).unwrap();
        let deserialized: MultiJudgeConsensus = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.final_score, 0.88);
        assert_eq!(deserialized.individual_results.len(), 2);
        assert_eq!(deserialized.strategy, "weighted_average");
    }

    // ── ValidationError ───────────────────────────────────────────────────────

    #[test]
    fn test_validation_error_display() {
        let exec_err = ValidationError::Execution("timeout".to_string());
        assert!(exec_err.to_string().contains("timeout"));

        let consensus_err = ValidationError::NoConsensus("disagreement".to_string());
        assert!(consensus_err.to_string().contains("disagreement"));

        let req_err = ValidationError::InvalidRequest("missing content".to_string());
        assert!(req_err.to_string().contains("missing content"));
    }

    // ── ValidationRequest ─────────────────────────────────────────────────────

    #[test]
    fn test_validation_request_creation() {
        let req = ValidationRequest {
            content: "fn main() {}".to_string(),
            criteria: "valid rust".to_string(),
            context: Some(serde_json::json!({"language": "rust"})),
        };
        assert_eq!(req.content, "fn main() {}");
        assert!(req.context.is_some());
    }

    #[test]
    fn test_validation_request_serialization() {
        let req = ValidationRequest {
            content: "some code".to_string(),
            criteria: "quality check".to_string(),
            context: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        let deserialized: ValidationRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.content, req.content);
        assert_eq!(deserialized.criteria, req.criteria);
        assert!(deserialized.context.is_none());
    }

    // ── ValidationSignal ──────────────────────────────────────────────────────

    #[test]
    fn test_validation_signal_serialization() {
        let signal = ValidationSignal {
            category: "performance".to_string(),
            score: 0.6,
            message: "O(n^2) loop detected".to_string(),
        };
        let json = serde_json::to_string(&signal).unwrap();
        let deserialized: ValidationSignal = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.category, "performance");
        assert_eq!(deserialized.score, 0.6);
    }

    // ── Code Fence Stripping (regression: markdown fences breaking JSON parsing) ──

    #[test]
    fn strip_code_fence_json_tag() {
        let input = "```json\n{\"key\": \"value\"}\n```";
        let result = OutputGradientValidator::strip_code_fence(input);
        assert_eq!(result.unwrap(), "{\"key\": \"value\"}");
    }

    #[test]
    fn strip_code_fence_no_language_tag() {
        let input = "```\n{\"key\": \"value\"}\n```";
        let result = OutputGradientValidator::strip_code_fence(input);
        assert_eq!(result.unwrap(), "{\"key\": \"value\"}");
    }

    #[test]
    fn strip_code_fence_uppercase_json_tag() {
        // Regression: LLMs sometimes emit ```JSON instead of ```json
        let input = "```JSON\n{\"key\": \"value\"}\n```";
        let result = OutputGradientValidator::strip_code_fence(input);
        assert_eq!(result.unwrap(), "{\"key\": \"value\"}");
    }

    #[test]
    fn strip_code_fence_with_leading_text() {
        let input = "Here is the result:\n```json\n{\"key\": \"value\"}\n```\n";
        let result = OutputGradientValidator::strip_code_fence(input);
        assert_eq!(result.unwrap(), "{\"key\": \"value\"}");
    }

    #[test]
    fn strip_code_fence_multiline_json() {
        // Regression test for the exact error scenario:
        // "Validation score 0.00 below minimum 1.00: Output is not valid JSON:
        //  expected ',' or '}' at line 18 column 71"
        let json_body = r#"{
  "analysis": {
    "score": 0.95,
    "reasoning": "The output meets all criteria",
    "signals": [
      {"category": "format", "score": 1.0, "message": "Valid JSON structure"},
      {"category": "content", "score": 0.9, "message": "Content is relevant"}
    ]
  },
  "metadata": {
    "judge_id": "validator-agent",
    "timestamp": "2026-04-09T12:00:00Z",
    "model": "claude-sonnet-4-20250514",
    "iteration": 1,
    "execution_id": "exec-12345",
    "additional_context": "This is a test with enough lines to reach line 18"
  }
}"#;
        let fenced = format!("```json\n{}\n```", json_body);
        let result = OutputGradientValidator::strip_code_fence(&fenced);
        let stripped = result.unwrap();
        // Must parse as valid JSON after stripping
        assert!(
            serde_json::from_str::<serde_json::Value>(&stripped).is_ok(),
            "Stripped content should be valid JSON but got: {stripped}"
        );
    }

    #[test]
    fn strip_code_fence_returns_none_without_fences() {
        let input = "{\"key\": \"value\"}";
        let result = OutputGradientValidator::strip_code_fence(input);
        assert!(result.is_none());
    }

    #[test]
    fn strip_code_fence_with_space_before_language_tag() {
        // Some LLMs emit ``` json instead of ```json
        let input = "``` json\n{\"key\": \"value\"}\n```";
        let result = OutputGradientValidator::strip_code_fence(input);
        assert_eq!(result.unwrap(), "{\"key\": \"value\"}");
    }

    #[test]
    fn extract_json_from_text_strips_fences() {
        let input = "Some preamble\n```json\n{\"result\": true}\n```\nSome postamble";
        let result = extract_json_from_text(input);
        assert_eq!(result.unwrap(), "{\"result\": true}");
    }

    #[test]
    fn extract_json_from_text_uppercase_tag() {
        let input = "```JSON\n{\"result\": true}\n```";
        let result = extract_json_from_text(input);
        assert_eq!(result.unwrap(), "{\"result\": true}");
    }

    #[tokio::test]
    async fn output_validator_passes_json_in_fences() {
        // Regression: OutputGradientValidator must strip markdown fences before
        // parsing and validating against JSON schema. Without stripping, the
        // fence markers cause serde_json to report "Output is not valid JSON".
        let schema = serde_json::json!({
            "type": "object",
            "required": ["result"],
            "properties": {
                "result": { "type": "boolean" }
            }
        });
        let validator = OutputGradientValidator::new("json".to_string(), Some(schema), None);
        let ctx = ValidationContext {
            task: "test".to_string(),
            output: "```json\n{\"result\": true}\n```".to_string(),
            exit_code: 0,
            stderr: String::new(),
            worker_mounts: vec![],
            policy_violations: vec![],
            tool_trajectory: vec![],
        };
        let result = validator.validate(&ctx).await.unwrap();
        assert_eq!(
            result.score, 1.0,
            "JSON in fences should pass validation but got: {}",
            result.reasoning
        );
    }

    /// An output that does not fit its declared schema is told where and what
    /// belongs there, which is enough to mend it, and not what it wrote.
    #[test]
    fn an_output_that_does_not_fit_is_told_the_place_and_not_its_value() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "size": { "type": "integer" } }
        });
        let validator = OutputGradientValidator::new("json".to_string(), Some(schema), None);
        let result = validator
            .check(r#"{"size": "cornerstone"}"#)
            .expect("it is checked");
        assert_eq!(result.score, 0.0);
        assert_eq!(
            result.reasoning,
            "Output does not conform to declared schema: at /size: value is not of type \"integer\""
        );
        assert_eq!(result.signals.len(), 1);
        assert_eq!(
            result.signals[0].message,
            "at /size: value is not of type \"integer\""
        );
    }

    #[test]
    fn a_pattern_that_asks_for_too_much_is_refused_in_a_sentence() {
        let pattern = Some(r"\w{150}".to_string());
        let validator = OutputGradientValidator::new("text".to_string(), None, pattern);
        let refused = validator.check("a").expect_err("the pattern is refused");
        assert!(
            refused.to_string().contains("asks for too much"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn output_validator_passes_json_in_uppercase_fences() {
        // Regression: ```JSON tag (uppercase) was not stripped, causing parse failure.
        let validator = OutputGradientValidator::new("json".to_string(), None, None);
        let ctx = ValidationContext {
            task: "test".to_string(),
            output: "```JSON\n{\"key\": \"value\"}\n```".to_string(),
            exit_code: 0,
            stderr: String::new(),
            worker_mounts: vec![],
            policy_violations: vec![],
            tool_trajectory: vec![],
        };
        let result = validator.validate(&ctx).await.unwrap();
        assert_eq!(
            result.score, 1.0,
            "JSON in uppercase-tagged fences should pass validation but got: {}",
            result.reasoning
        );
    }
}
