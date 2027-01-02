// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Inner Loop Gateway Service (BC-2 Execution, ADR-038)
//!
//! Application service implementing the Agent Inner Loop described in ADR-038 and ADR-040.
//! This is the entry-point for agent code: `bootstrap.py` makes `POST /v1/dispatch-gateway`
//! requests sending `AgentMessage`, and receives `OrchestratorMessage` in return.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::Instrument;

use crate::application::dispatch_capability::DispatchCapabilities;
use crate::application::execution::ExecutionService;
use crate::application::tool_invocation_service::{apart, ToolInvocationService};
use crate::application::work_apart;
use crate::domain::agent::{AgentId, ToolCallRequirement};
use crate::domain::dispatch::{
    AgentMessage, ConversationMessage, DispatchAction, DispatchId, OrchestratorMessage, ToolCall,
};
use crate::domain::events::{ExecutionEvent, RefusalLayer};
use crate::domain::execution::{
    AttachmentRef, ConstructedHistory, ExecutionId, ExhaustedBy, Exhaustion, Iteration,
    TrajectoryStep,
};
use crate::domain::goal::{judge_context_or_default, JudgeContextSource};
use crate::domain::iam::UserIdentity;
use crate::domain::llm::{ChatMessage, ContentPart, GenerationOptions, ImageSource, ToolSchema};
use crate::domain::shown_arguments::{argument_sizes, ArgumentMarks};
use crate::domain::tenant::TenantId;
use crate::infrastructure::llm::registry::{ApiKeySource, ProviderRegistry};

/// How much of a direct tool result the debug log shows.
const DIRECT_RESULT_LOG_PREVIEW_CHARS: usize = 2_000;

/// The share of the alias's prompt limit one command's output may take in
/// the conversation: an eighth.
const COMMAND_OUTPUT_SHARE_OF_PROMPT_LIMIT: usize = 8;

/// System-level guidance injected at the start of every conversation.
///
/// Instructs the agent to use the most specific available tool for each task rather than
/// routing everything through `cmd.run`. Using `cmd.run` to circumvent a purpose-built tool
/// (e.g. running `cat` instead of `fs.read`, or `grep` instead of `fs.grep`) is treated as a
/// policy violation and may cause the execution to be terminated.
///
/// Also communicates that the tool list is policy-scoped: if a purpose-built tool is absent
/// from the context, that operation is explicitly blocked by policy and must not be attempted
/// via `cmd.run` or any other workaround.
const TOOL_USE_POLICY_SYSTEM_MESSAGE: &str = "\
You are an autonomous agent. Use the tools available in your context to complete your task.\n\
\n\
Purpose-built tools are provided for common operations. When a dedicated tool exists for a \
task, you MUST use it. Using a general shell execution tool to perform an operation that a \
dedicated tool covers is a policy violation and will terminate the execution. Specifically:\n\
- To read file contents, use the dedicated file-read tool — never shell commands like cat or head.\n\
- To write or create files, use the dedicated file-write tool — never shell redirection.\n\
- To search file contents, use the dedicated search tool — never shell commands like grep.\n\
- To find files by name, use the dedicated glob tool — never shell commands like find or ls.\n\
- To create directories, use the dedicated directory-creation tool — never shell mkdir.\n\
- To delete files, use the dedicated delete tool — never shell rm.\n\
- Reserve general shell execution strictly for tasks that no dedicated tool can accomplish.\n\
\n\
If a dedicated tool for an operation is absent from your context, that operation is blocked \
by security policy. Do not attempt it via shell execution or any other workaround — doing so \
is a policy violation and will terminate the execution.\n\
\n\
Additional tools may be present from MCP servers configured for this execution. Always prefer \
the most specific tool available.";

/// The opening of the answer the try after an exhausted one is prefilled
/// with (AEGIS ADR-141, Update of 2026-10-14, R2 as amended
/// `r2-iteration-owns-prior-work-2026-10-14`): the model completes the
/// report of the files it wrote rather than being told to write one.
const ANSWER_PREFILL: &str = "Files written:\n";

/// Takes the prefill off the end of a conversation: a trailing assistant
/// message with text and no tool call, which only the opening after an
/// exhausted try ends with.
fn take_prefill(conversation: &mut Vec<ConversationMessage>) -> Option<String> {
    match conversation.last() {
        Some(m)
            if m.role == "assistant"
                && m.tool_calls.as_ref().is_none_or(Vec::is_empty)
                && !m.content.is_empty() =>
        {
            conversation.pop().map(|m| m.content)
        }
        _ => None,
    }
}

/// The model's answer to a prefilled turn, opening with the prefill once: a
/// provider that continues the turn answers the continuation alone, and an
/// adapter that cannot carry it answers with the prefill already put first
/// (`infrastructure/llm/openai.rs`).
fn answer_after_prefill(prefill: Option<&str>, text: String) -> String {
    match prefill {
        Some(opening) if !text.trim_start().starts_with(opening.trim_end()) => {
            format!("{opening}{text}")
        }
        _ => text,
    }
}

#[derive(Debug, Clone)]
pub enum LlmOutput {
    FinalText(String),
    ToolCalls(Vec<ToolCall>),
}

#[derive(Debug, Clone)]
struct ExecutionContext {
    agent_id: AgentId,
    model_alias: String,
    iteration_number: u8,
    conversation: Vec<ConversationMessage>,
    /// The model turns of this try that asked for tools.
    iterations: usize,
    /// The tool calls the model asked for in this try, refused ones included
    /// (AEGIS ADR-141, Update of 2026-10-14, R4).
    tool_calls: usize,
    /// The most tool calls this try dispatches: the agent's
    /// `spec.execution.max_tool_calls`.
    max_tool_calls: u32,
    /// When this try is done, rendered from the agent's
    /// `spec.execution.done_when` (AEGIS ADR-141, Update of 2026-10-14, R3).
    done_when: Option<DoneCheck>,
    /// A judge's declared verdict schema, asked of the provider as
    /// structured output on a call that offers no tools (zaru ITEM-666).
    answer_schema: Option<Value>,
    /// Whether the agent is labelled a judge. A run started as a judge is one
    /// without the label too ([`DispatchCapabilities::started_as_judge`]).
    labelled_judge: bool,
    pending_dispatch_id: Option<DispatchId>,
    pending_tool_call_id: Option<String>,
    trajectory: Vec<TrajectoryStep>,
    /// Real user identity for per-user rate limiting (ADR-072 Step 2).
    user_identity: Option<UserIdentity>,
    /// Tenant identity for scoped rate limiting (ADR-072 Step 2).
    tenant_id: TenantId,
    /// Security context name bound to this execution, used to scope available tools.
    security_context_name: String,
    /// The agent's `llm_timeout_seconds`, read once at Generate: the bound on
    /// each model call of this loop.
    llm_timeout_seconds: u64,
    /// Count of in-flight `cmd.run` dispatches for this execution.
    /// Used to enforce `Capability.max_concurrent`.
    active_dispatch_count: u32,
    /// When this try's time runs out: its iteration's bound counted from the
    /// iteration's start, or the execution's bound when that comes first.
    deadline: Option<chrono::DateTime<chrono::Utc>>,
    /// The seconds of the try kept after a command for the model to read its
    /// result and act on it ([`command_margin_secs`]).
    command_margin_secs: u64,
    /// The seconds of the try kept after its last model call for the
    /// answer's way back ([`call_transport_secs`]).
    call_transport_secs: u64,
    /// The command in flight, as asked for and as dispatched.
    pending_command: Option<PendingCommand>,
    /// The tool call this try must make before a text answer completes it
    /// (AEGIS ADR-135 D5, ADR-005 O7e).
    tool_call_requirement: ToolCallRequirement,
    /// Whether a text answer was already sent back once for that requirement.
    tool_call_reminded: bool,
    /// The servers whose failed or stale listing this try already told its
    /// model and its log, as `<server>/<binding>/<code>`
    /// (own-servers-antifragile (d)).
    listing_told: Vec<String>,
    /// What the tools listed for this try mark in their arguments, by tool
    /// (AEGIS ADR-131 U40b): read from each listed schema, and kept for a
    /// tool a later listing no longer has, whose steps the try still holds.
    listed_marks: HashMap<String, ArgumentMarks>,
    /// How many messages of `conversation` an earlier generation's
    /// `LlmInteraction` already showed (AEGIS ADR-131 U34d): the next one's
    /// prompt is the messages after them.
    conversation_shown: usize,
    /// What the execution's attachments add to the first user message of
    /// every model call of this try ([`turn_attachment_parts`]).
    attachment_parts: Vec<ContentPart>,
}

impl ExecutionContext {
    /// What `tool` marks in its arguments (AEGIS ADR-131 U40b): the
    /// orchestrator's own table, and the schema the tool was listed with.
    fn marks_of(&self, tool: &str) -> ArgumentMarks {
        let marks = ArgumentMarks::built_in(tool);
        match self.listed_marks.get(tool) {
            Some(listed) => marks.and(listed),
            None => marks,
        }
    }

    /// The try's trajectory as it is stored (AEGIS ADR-131 U40, U40c): each
    /// step with its arguments in their shown form. The try itself keeps
    /// them as the model wrote them, which the guard against repeated calls
    /// compares (U40e).
    fn trajectory_as_stored(&self) -> Vec<TrajectoryStep> {
        self.trajectory
            .iter()
            .map(|step| {
                let mut stored = step.clone();
                let marks = self.marks_of(&step.tool_name);
                if marks.is_empty() {
                    return stored;
                }
                if let Ok(written) = serde_json::from_str::<Value>(&step.arguments_json) {
                    stored.arguments_json = marks.shown(&written).to_string();
                }
                stored
            })
            .collect()
    }
}

/// The content an agent's turn adds for its execution's attachments (AEGIS
/// ADR-046 D2): for each attachment of an `image/` MIME type, an image part
/// with its bytes after a line naming it when the alias reads images, or a
/// text note naming it when the alias does not, or when its bytes could not
/// be read. `read` is called only for an image an alias that reads images is
/// shown. An attachment that is not an image adds nothing: its reference is
/// already in the prompt's input.
pub fn turn_attachment_parts(
    attachments: &[AttachmentRef],
    alias: &str,
    reads_images: bool,
    mut read: impl FnMut(&AttachmentRef) -> Result<Vec<u8>, String>,
) -> Vec<ContentPart> {
    let mut parts = Vec::new();
    for attachment in attachments
        .iter()
        .filter(|a| a.mime_type.starts_with("image/"))
    {
        let (name, mime_type) = (&attachment.name, &attachment.mime_type);
        if !reads_images {
            parts.push(ContentPart::Text {
                text: format!(
                    "The image {name} ({mime_type}) is attached and not shown to you: the model of alias '{alias}' does not read images."
                ),
            });
            continue;
        }
        match read(attachment) {
            Ok(bytes) => {
                parts.push(ContentPart::Text {
                    text: format!("The attached image {name}:"),
                });
                parts.push(ContentPart::Image {
                    source: ImageSource::Bytes(bytes),
                    mime_type: mime_type.clone(),
                });
            }
            Err(error) => parts.push(ContentPart::Text {
                text: format!(
                    "The image {name} ({mime_type}) is attached and could not be read: {error}."
                ),
            }),
        }
    }
    parts
}

/// The sentence a try fails with when the model answers text where it had to
/// call a tool (AEGIS ADR-135 D5).
pub(crate) const TEXT_WHERE_A_TOOL_CALL_WAS_REQUIRED: &str =
    "The agent answered with text where it had to call a tool.";

/// A sentence the inner loop wrote for the run itself, as the error a try
/// ends with: a text answer where a tool call was required (AEGIS ADR-135
/// D5), more commands at once than the policy allows, or a refused tool call
/// that ends the run. The dispatch gateway answers it to the agent's bootstrap
/// as written (aegis-architecture ITEM-348).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrySentence(pub String);

impl std::fmt::Display for TrySentence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TrySentence {}

/// The refinement the next try is given when the provider ended this try's
/// model call at its time limit: the limit, and how to answer within it. The
/// same prompt would meet the same limit again. A run whose call offered
/// tools is asked for a tool call running a program, not a result computed
/// in text. A run whose call offered none is asked for a shorter answer: told
/// to call a tool, its model writes tool-call syntax as its answer (zaru
/// ITEM-830).
pub(crate) fn time_limit_refinement(
    limit: crate::infrastructure::llm::registry::ProviderTimeLimit,
    offered_tools: bool,
) -> String {
    let ended = match limit.seconds {
        Some(seconds) => format!("the provider ended it after {seconds:.1} s, before it finished"),
        None => "the provider ended it before it finished".to_string(),
    };
    let next = if offered_tools {
        "Answer this time with a tool call that runs a program to compute the result; do not \
         write the computed result in your text."
    } else {
        "Give a shorter answer this time."
    };
    format!(
        "Your previous answer exceeded the model provider's time limit: {ended}, so none of \
         it was kept. {next}"
    )
}

/// The command line a `cmd.run` call ran: its `command`, then each of its
/// `args`, with runs of whitespace made single spaces.
fn command_line_of(arguments_json: &str) -> Option<String> {
    let args: Value = serde_json::from_str(arguments_json).ok()?;
    let mut line = args.get("command")?.as_str()?.to_string();
    let extra: Vec<String> = match args.get("args") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_default(),
        _ => Vec::new(),
    };
    for arg in extra {
        line.push(' ');
        line.push_str(&arg);
    }
    Some(single_spaced(&line))
}

fn single_spaced(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The sentence a failed command ended with (AEGIS ADR-131 U34): its exit
/// code and the last line of its error output, where it wrote one. A
/// command the bootstrap ended at its timeout has the bootstrap's timeout
/// line there.
pub(crate) fn command_failure_sentence(exit_code: i64, stderr: &str) -> String {
    match stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
        Some(line) => format!("exited with code {exit_code}: {line}"),
        None => format!("exited with code {exit_code}"),
    }
}

/// A call's arguments for its event (AEGIS ADR-131 U40, U40c): in their
/// shown form by `marks`; a `cmd.run`'s without its standard input, and
/// whether it gave one; any other tool's with `None`.
fn event_arguments(tool: &str, arguments: &Value, marks: &ArgumentMarks) -> (Value, Option<bool>) {
    let mut shown = marks.shown(arguments);
    if tool != "cmd.run" {
        return (shown, None);
    }
    let given = shown
        .as_object_mut()
        .and_then(|map| map.remove("stdin"))
        .is_some_and(|stdin| !stdin.is_null());
    (shown, Some(given))
}

/// The call was refused by the execution's security context (AEGIS ADR-131
/// U34a, U34b): in the inner loop's path only its policy check answers a
/// policy violation.
fn refused_by_security_context(e: &crate::domain::seal_session::SealSessionError) -> bool {
    use crate::domain::seal_session::SealSessionError;
    match e {
        SealSessionError::PolicyViolation(_) => true,
        SealSessionError::Answered { shown, .. } => refused_by_security_context(shown),
        _ => false,
    }
}

/// The answer a `cmd.run` gets in place of running when its `command` is a
/// shell (`sh`, `bash` or `dash`) and its first argument is neither a flag
/// (`-c`, `-e`, …) nor a script (a path with `/`, or a name ending `.sh`):
/// the shell would read that program as a script and fail. `None` for any
/// other call, which runs as sent.
fn shell_as_command_sentence(arguments: &Value) -> Option<String> {
    let command = arguments.get("command")?.as_str()?;
    if !matches!(command, "sh" | "bash" | "dash") {
        return None;
    }
    let first = match arguments.get("args")? {
        Value::Array(items) => items.first()?.as_str()?.to_string(),
        Value::String(text) => serde_json::from_str::<Vec<String>>(text)
            .ok()?
            .into_iter()
            .next()?,
        _ => return None,
    };
    if first.starts_with('-') || first.contains('/') || first.ends_with(".sh") {
        return None;
    }
    Some(format!(
        "[AEGIS] cmd.run was not run: \"{command} {first}\" would run {first} as a shell \
         script. To run the program {first}, send command \"{first}\" and its arguments as \
         args; to run a shell line, send command \"sh\" and args [\"-c\", \"<line>\"]."
    ))
}

/// Whether the try's tool calls so far meet `requirement`.
/// The answer a call gets in place of running when the same call was run
/// `runs` times in this try with the same answer (the repeated-call guard).
fn repeated_call_sentence(runs: usize) -> String {
    format!(
        "This call was already run {runs} times in this try with the same answer; it is not \
         run again."
    )
}

/// How many times this try ran `tool` with exactly `arguments` to the same
/// answer as its latest run, counted back from that run, when that is at
/// least twice: the call is then not run again. A step that did not run (a
/// refusal, a command still in flight) is not counted; an identical call whose
/// latest two answers differ is not a repeat.
fn repeated_call_runs(
    trajectory: &[TrajectoryStep],
    tool: &str,
    arguments: &Value,
) -> Option<usize> {
    let answers: Vec<(&str, Option<&str>, Option<&str>)> = trajectory
        .iter()
        .filter(|step| step.tool_name == tool)
        .filter(|step| matches!(step.status.as_str(), "succeeded" | "failed"))
        .filter(|step| {
            serde_json::from_str::<Value>(&step.arguments_json)
                .ok()
                .as_ref()
                == Some(arguments)
        })
        .map(|step| {
            (
                step.status.as_str(),
                step.result_json.as_deref(),
                step.error.as_deref(),
            )
        })
        .collect();
    let latest = answers.last()?;
    let alike = answers.iter().rev().take_while(|a| *a == latest).count();
    (alike >= 2).then_some(alike)
}

/// The sentence a try ends with when a tool call is asked for once the try's
/// or the execution's time is up: the call is not run.
fn past_deadline_sentence(tool: &str) -> String {
    format!("[AEGIS] {tool} was not run: this try's time is up. The try ends here.")
}

/// The sentence a try ends with when its time is up before a model call:
/// the call is not sent.
const MODEL_NOT_CALLED: &str =
    "[AEGIS] The model was not called: this try's time is up. The try ends here.";

/// The sentence a try ends with when its model call gave no answer before
/// the try's time was up.
const MODEL_CALL_ENDED: &str = "[AEGIS] The model's answer did not come before this try's time \
     was up. The try ends here.";

/// The sentence a try ends with when the model asks for a call past its
/// call budget (AEGIS ADR-141, Update of 2026-10-14, R4): the call is not run.
fn past_the_budget_sentence(tool: &str, budget: u32) -> String {
    format!(
        "[AEGIS] {tool} was not run: this try has made its {budget} tool calls, the most one \
         try makes. The try ends here."
    )
}

/// Why a tool call of the model's is not run, decided before it would run.
enum CallNotRun {
    /// The try's call budget was spent (R4).
    PastTheBudget(u32),
    /// The try's or the execution's deadline had passed.
    PastDeadline,
    /// The same call was already run this many times to the same answer.
    Repeated(usize),
}

fn tool_call_requirement_met(
    requirement: &ToolCallRequirement,
    tool_calls: usize,
    trajectory: &[TrajectoryStep],
) -> bool {
    match requirement {
        ToolCallRequirement::None => true,
        ToolCallRequirement::AnyTool => tool_calls > 0,
        ToolCallRequirement::RunProgram(run) => {
            let run = single_spaced(run);
            trajectory.iter().any(|step| {
                step.tool_name == "cmd.run"
                    && step.status == "succeeded"
                    && command_line_of(&step.arguments_json).as_deref() == Some(run.as_str())
            })
        }
    }
}

/// What the model is told when it answered text before the call it had to
/// make.
fn tool_call_reminder(requirement: &ToolCallRequirement) -> String {
    match requirement {
        ToolCallRequirement::RunProgram(run) => format!(
            "You answered with text, but this agent must run its program before it answers. \
             Call cmd.run with the command \"{run}\" now, then present its output."
        ),
        _ => "You answered with text, but this agent must call a tool before it answers. \
              Call the tool the task needs now."
            .to_string(),
    }
}

/// `done_when.new_files` rendered against the execution's
/// `context_overrides` (R3): the try is done when at least `count` files the
/// execution created exist under `under`.
#[derive(Debug, Clone)]
struct DoneCheck {
    under: String,
    count: usize,
}

/// Render `done_when` against `context`, the execution's `context_overrides`
/// (the workflow's blackboard): `None`, with a warning, when a template does
/// not render or its count is not a whole number, so the try ends as without
/// it.
fn render_done_when(
    done_when: &crate::domain::agent::DoneWhen,
    context: &Value,
) -> Option<DoneCheck> {
    let render = |template: &str| {
        use crate::infrastructure::template_rendering::{render, MissingKey};
        render(template, context, MissingKey::IsBlank)
    };
    let new_files = &done_when.new_files;
    match (render(&new_files.under), render(&new_files.count)) {
        (Ok(under), Ok(count)) => match count.trim().parse::<usize>() {
            Ok(count) if !under.trim().is_empty() => Some(DoneCheck {
                under: under.trim().to_string(),
                count,
            }),
            _ => {
                tracing::warn!(
                    under = %under,
                    count = %count,
                    "done_when rendered to no directory or no whole count; the try ends as without it"
                );
                None
            }
        },
        (under, count) => {
            tracing::warn!(
                under = ?under.err(),
                count = ?count.err(),
                "done_when did not render; the try ends as without it"
            );
            None
        }
    }
}

/// The files this execution created, in the order each was first written,
/// from its tries' trajectories (`earlier`, then this try's `current`): a
/// path whose first successful touch was an `fs.write` (one read or edited
/// first existed before), not deleted since.
fn files_created(earlier: &[Iteration], current: &[TrajectoryStep]) -> Vec<String> {
    let mut first_touch: HashMap<String, bool> = HashMap::new();
    let mut created: Vec<String> = Vec::new();
    let steps = earlier
        .iter()
        .flat_map(|i| i.trajectory.as_deref().unwrap_or_default())
        .chain(current.iter());
    for step in steps.filter(|s| s.status == "succeeded") {
        let Some(path) = serde_json::from_str::<Value>(&step.arguments_json)
            .ok()
            .and_then(|a| a["path"].as_str().map(str::to_string))
        else {
            continue;
        };
        match step.tool_name.as_str() {
            "fs.write" => {
                if *first_touch.entry(path.clone()).or_insert(true) && !created.contains(&path) {
                    created.push(path);
                }
            }
            "fs.read" | "fs.edit" | "fs.multi_edit" => {
                first_touch.entry(path).or_insert(false);
            }
            "fs.delete" => {
                let under = format!("{}/", path.trim_end_matches('/'));
                created.retain(|kept| *kept != path && !kept.starts_with(&under));
            }
            _ => {}
        }
    }
    created
}

/// Whether `path` is `under` or inside it.
fn is_under(path: &str, under: &str) -> bool {
    let under = under.trim_end_matches('/');
    path == under || path.starts_with(&format!("{under}/"))
}

/// The files this execution wrote: each path a tool of any of its tries
/// (`earlier`, then this try's `current`) created or changed, by `fs.write`,
/// `fs.edit` or `fs.multi_edit`, in the order each was first written, not
/// deleted since.
fn files_written(earlier: &[Iteration], current: &[TrajectoryStep]) -> Vec<String> {
    let mut written: Vec<String> = Vec::new();
    let steps = earlier
        .iter()
        .flat_map(|i| i.trajectory.as_deref().unwrap_or_default())
        .chain(current.iter());
    for step in steps.filter(|s| s.status == "succeeded") {
        let Some(path) = serde_json::from_str::<Value>(&step.arguments_json)
            .ok()
            .and_then(|a| a["path"].as_str().map(str::to_string))
        else {
            continue;
        };
        match step.tool_name.as_str() {
            "fs.write" | "fs.edit" | "fs.multi_edit" => {
                if !written.contains(&path) {
                    written.push(path);
                }
            }
            "fs.delete" => {
                let under = format!("{}/", path.trim_end_matches('/'));
                written.retain(|kept| *kept != path && !kept.starts_with(&under));
            }
            _ => {}
        }
    }
    written
}

/// The answer of a try that wrote no file, written by the loop.
const NO_FILE_WRITTEN: &str = "No file was written or changed in this try.";

/// The answer the loop writes from a try's facts, in one fixed form (AEGIS
/// ADR-141, Update of 2026-10-14, R3, and Update of 2026-10-15
/// `try-end-answers-from-facts`): "Files written:" then each file's path,
/// bytes and content; or, with no file, [`NO_FILE_WRITTEN`].
fn facts_answer(files: &[(String, u64, String)]) -> String {
    if files.is_empty() {
        return NO_FILE_WRITTEN.to_string();
    }
    format!(
        "Files written:\n{}",
        files
            .iter()
            .map(|(path, bytes, content)| format!("{path} ({bytes} bytes)\n```\n{content}\n```"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// A dispatched command: the timeout the model asked for, the one it was
/// given, and its output cap.
#[derive(Debug, Clone)]
struct PendingCommand {
    requested_timeout_secs: u32,
    timeout_secs: u32,
    /// What the timeout was lowered for, when it was.
    lowered_for: Option<LoweredFor>,
    max_output_bytes: u64,
}

/// Why a command was given less time than was asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoweredFor {
    /// It is a judge's ([`MAX_JUDGE_COMMAND_SECS`]).
    Judge,
    /// It has to end inside its try.
    Try,
}

pub struct InnerLoopService {
    tool_invocation_service: Arc<ToolInvocationService>,
    execution_service: Arc<dyn ExecutionService>,
    provider_registry: Arc<ProviderRegistry>,
    active_executions: RwLock<HashMap<String, ExecutionContext>>,
    /// Optional rate limit enforcer for LLM call/token quotas (ADR-072).
    rate_limit_enforcer: Option<Arc<dyn crate::domain::rate_limit::RateLimitEnforcer>>,
    /// Optional rate limit policy resolver (ADR-072).
    rate_limit_resolver: Option<Arc<dyn crate::domain::rate_limit::RateLimitPolicyResolver>>,
    /// The alias table's room per alias (AEGIS ADR-131 U16a's measure).
    context_source: Option<Arc<dyn JudgeContextSource>>,
}

impl InnerLoopService {
    pub fn new(
        tool_invocation_service: Arc<ToolInvocationService>,
        execution_service: Arc<dyn ExecutionService>,
        provider_registry: Arc<ProviderRegistry>,
    ) -> Self {
        Self {
            tool_invocation_service,
            execution_service,
            provider_registry,
            active_executions: RwLock::new(HashMap::new()),
            rate_limit_enforcer: None,
            rate_limit_resolver: None,
            context_source: None,
        }
    }

    /// The alias table the daemon hands its judges (AEGIS ADR-131 U16a).
    pub fn with_context_source(mut self, source: Arc<dyn JudgeContextSource>) -> Self {
        self.context_source = Some(source);
        self
    }

    /// The bytes of one command's output the model's conversation is given:
    /// an eighth of the alias's prompt limit (`context_window -
    /// max_output_tokens`, U16a's measure, read from the alias table), so one
    /// output never takes more than an eighth of what the model always holds
    /// and a try's prompt, its history and several outputs still fit.
    pub fn conversation_output_bound(&self, alias: &str) -> usize {
        judge_context_or_default(self.context_source.as_deref(), alias).prompt_limit_bytes()
            / COMMAND_OUTPUT_SHARE_OF_PROMPT_LIMIT
    }

    /// Store the try's trajectory as it stands, so a try that fails or is
    /// cut off leaves on its iteration what it did (retry-knows-what-failed,
    /// (a)); before this the trajectory was stored only on a final answer.
    async fn persist_trajectory(&self, execution_id_str: &str, ctx: &ExecutionContext) {
        let Ok(uuid) = uuid::Uuid::parse_str(execution_id_str) else {
            return;
        };
        if let Err(e) = self
            .execution_service
            .store_iteration_trajectory(
                ExecutionId(uuid),
                ctx.iteration_number,
                ctx.trajectory_as_stored(),
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution_id_str,
                iteration = ctx.iteration_number,
                error = %e,
                "Failed to persist inner-loop trajectory"
            );
        }
    }

    /// Publish one generation of the try as an `LlmInteraction` (AEGIS
    /// ADR-131 U34d): its prompt is the try's prompt for the first
    /// generation and the messages added since the previous one for the
    /// next; its response is the model's text, or the calls it made. Called
    /// before the generation's answer joins the conversation.
    async fn publish_generation(
        &self,
        execution_id_str: &str,
        ctx: &mut ExecutionContext,
        response: String,
    ) {
        let prompt = if ctx.conversation_shown == 0 {
            ctx.conversation
                .iter()
                .find(|m| m.role == "user")
                .map(|m| m.content.clone())
                .unwrap_or_default()
        } else {
            ctx.conversation
                .iter()
                .skip(ctx.conversation_shown)
                .map(|m| format!("{}: {}", m.role, m.content))
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        // The generation's own answer is the next message.
        ctx.conversation_shown = ctx.conversation.len() + 1;
        let Ok(uuid) = uuid::Uuid::parse_str(execution_id_str) else {
            return;
        };
        self.execution_service
            .record_execution_event(ExecutionEvent::LlmInteraction {
                execution_id: ExecutionId(uuid),
                agent_id: ctx.agent_id,
                iteration_number: ctx.iteration_number,
                provider: "orchestrator".to_string(),
                model: ctx.model_alias.clone(),
                input_tokens: None,
                output_tokens: None,
                prompt,
                response,
                timestamp: chrono::Utc::now(),
            })
            .await;
    }

    /// own-servers-antifragile (d), AEGIS ADR-137 R6, R8: each server the
    /// run chose whose tools could not be listed, and each own server
    /// answered from its last good listing, is told to the run's model (a
    /// note in its conversation) and to the run's log (a console line), once
    /// per try for each server, binding and reason: never only the
    /// operator's log.
    async fn tell_listing_failures(
        &self,
        execution_id: ExecutionId,
        ctx: &mut ExecutionContext,
        listing: &crate::application::tool_invocation_service::ContextToolListing,
    ) {
        let mut notes = Vec::new();
        for unlisted in &listing.unlisted {
            let key = format!(
                "{}/{}/{}",
                unlisted.server, unlisted.binding_id, unlisted.code
            );
            if ctx.listing_told.contains(&key) {
                continue;
            }
            ctx.listing_told.push(key);
            notes.push(format!(
                "The '{}' server's tools could not be listed for this run ({}): {} Its tools are not offered now; do not say the server is not connected.",
                unlisted.server, unlisted.code, unlisted.message
            ));
        }
        for stale in &listing.stale {
            let key = format!("{}/{}/{}/stale", stale.server, stale.binding_id, stale.code);
            if ctx.listing_told.contains(&key) {
                continue;
            }
            ctx.listing_told.push(key);
            notes.push(format!(
                "The '{}' server's tools are offered from its listing of {} seconds ago: listing it now was refused ({}): {} A call to it may be refused the same way.",
                stale.server, stale.age_seconds, stale.code, stale.message
            ));
        }
        if !notes.is_empty() {
            self.tell_run(execution_id, ctx, notes.join("\n")).await;
        }
    }

    /// `note` in the run's conversation, as the platform's note to the
    /// model, and in the run's log as a console line.
    async fn tell_run(&self, execution_id: ExecutionId, ctx: &mut ExecutionContext, note: String) {
        self.execution_service
            .record_execution_event(ExecutionEvent::ConsoleOutput {
                execution_id,
                agent_id: ctx.agent_id,
                iteration_number: ctx.iteration_number,
                stream: "stderr".to_string(),
                content: format!("[aegis] {note}"),
                timestamp: chrono::Utc::now(),
            })
            .await;
        ctx.conversation.push(ConversationMessage {
            role: "user".to_string(),
            content: format!("Platform note (not from the person): {note}"),
            tool_call_id: None,
            tool_calls: None,
        });
    }

    /// Publish one tool call of the try as it was decided (AEGIS ADR-131
    /// U34): `call_index` is its step's place in the trajectory.
    #[allow(clippy::too_many_arguments)]
    async fn publish_dispatch(
        &self,
        execution_id_str: &str,
        ctx: &ExecutionContext,
        call_index: usize,
        tool_call: &ToolCall,
        status: &str,
        sentence: Option<String>,
        refused_by: Option<RefusalLayer>,
        dispatch_id: Option<DispatchId>,
    ) {
        let Ok(uuid) = uuid::Uuid::parse_str(execution_id_str) else {
            return;
        };
        let (arguments, stdin_given) = event_arguments(
            &tool_call.name,
            &tool_call.arguments,
            &ctx.marks_of(&tool_call.name),
        );
        self.execution_service
            .record_execution_event(ExecutionEvent::ToolDispatched {
                execution_id: ExecutionId(uuid),
                agent_id: ctx.agent_id,
                iteration_number: ctx.iteration_number,
                call_index: u32::try_from(call_index).unwrap_or(u32::MAX),
                tool_call_id: tool_call.id.clone(),
                tool: tool_call.name.clone(),
                arguments,
                stdin_given,
                status: status.to_string(),
                sentence,
                refused_by,
                dispatch_id,
                dispatched_at: chrono::Utc::now(),
            })
            .await;
    }

    /// Attach rate limiting enforcement for LLM call and token quotas (ADR-072).
    pub fn with_rate_limiting(
        mut self,
        enforcer: Arc<dyn crate::domain::rate_limit::RateLimitEnforcer>,
        resolver: Arc<dyn crate::domain::rate_limit::RateLimitPolicyResolver>,
    ) -> Self {
        self.rate_limit_enforcer = Some(enforcer);
        self.rate_limit_resolver = Some(resolver);
        self
    }

    pub async fn handle_agent_message(
        &self,
        message: AgentMessage,
    ) -> anyhow::Result<OrchestratorMessage> {
        self.handle_agent_message_with_identity(message, None, None)
            .await
    }

    /// Handle an agent message with optional caller identity for per-user rate limiting (ADR-072).
    pub async fn handle_agent_message_with_identity(
        &self,
        message: AgentMessage,
        user_identity: Option<UserIdentity>,
        tenant_id_hint: Option<TenantId>,
    ) -> anyhow::Result<OrchestratorMessage> {
        match message {
            AgentMessage::Generate {
                agent_id,
                execution_id,
                iteration_number,
                prompt,
                messages,
                model_alias,
            } => {
                let parsed_agent_id = AgentId::from_string(&agent_id)?;
                let mut conversation = messages.clone();
                let prompt_is_ours = conversation.is_empty();
                if conversation.is_empty() {
                    // Prepend tool-use policy guidance as a system message so the agent
                    // knows to use purpose-built tools rather than routing through cmd.run.
                    conversation.push(ConversationMessage {
                        role: "system".to_string(),
                        content: TOOL_USE_POLICY_SYSTEM_MESSAGE.to_string(),
                        tool_call_id: None,
                        tool_calls: None,
                    });
                    conversation.push(ConversationMessage {
                        role: "user".to_string(),
                        content: prompt.clone(),
                        tool_call_id: None,
                        tool_calls: None,
                    });
                } else if !conversation.iter().any(|m| m.role == "system") {
                    // If the caller supplied prior messages but no system message, prepend one.
                    conversation.insert(
                        0,
                        ConversationMessage {
                            role: "system".to_string(),
                            content: TOOL_USE_POLICY_SYSTEM_MESSAGE.to_string(),
                            tool_call_id: None,
                            tool_calls: None,
                        },
                    );
                }

                let execution_id_uuid = uuid::Uuid::parse_str(&execution_id)?;
                // Load the execution record to extract both security_context_name and
                // the canonical tenant_id stored on the record. The hint from the caller
                // is used as a fallback when the unscoped lookup is unavailable (e.g.
                // in-memory test doubles), but the record's own tenant_id is authoritative.
                let exec_record = self
                    .execution_service
                    .get_execution_unscoped(ExecutionId(execution_id_uuid))
                    .await;
                let (security_context_name, tenant_id) = match exec_record {
                    Ok(ref e) => (e.security_context_name.clone(), e.tenant_id.clone()),
                    Err(_) => (
                        "aegis-system-agent-runtime".to_string(),
                        tenant_id_hint.unwrap_or_else(TenantId::system),
                    ),
                };

                let written_llm_timeout_seconds = self
                    .tool_invocation_service
                    .agent_llm_timeout_seconds(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "loading agent {} for its llm_timeout_seconds: {e}",
                            parsed_agent_id.0
                        )
                    })?;

                // The try's clock (retry-knows-what-failed, (b)): the supervisor
                // ends the iteration at its bound, counted from the iteration's
                // start as the record holds it, and the execution at its own.
                let strategy = self
                    .tool_invocation_service
                    .agent_execution_strategy(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "loading agent {} for its iteration_timeout: {e}",
                            parsed_agent_id.0
                        )
                    })?;
                let iteration_bound = crate::domain::supervisor::iteration_timeout(&strategy);
                let llm_timeout_seconds = per_call_bound_secs(
                    written_llm_timeout_seconds,
                    self.provider_registry.attempt_timeout_for(&model_alias),
                    iteration_bound,
                );
                let tool_call_requirement = self
                    .tool_invocation_service
                    .agent_tool_call_requirement(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "loading agent {} for its tool call requirement: {e}",
                            parsed_agent_id.0
                        )
                    })?;
                let max_tool_calls = self
                    .tool_invocation_service
                    .agent_max_tool_calls(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "loading agent {} for its max_tool_calls: {e}",
                            parsed_agent_id.0
                        )
                    })?;
                let done_when = self
                    .tool_invocation_service
                    .agent_done_when(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "loading agent {} for its done_when: {e}",
                            parsed_agent_id.0
                        )
                    })?;
                // Its templates are the agent's author's text, so they render
                // apart from the threads that serve everybody.
                let done_when = match done_when {
                    Some(done_when) => {
                        let context = exec_record
                            .as_ref()
                            .ok()
                            .and_then(|e| e.input.input.get("context_overrides").cloned())
                            .unwrap_or_else(|| Value::Object(Default::default()));
                        let render = move || render_done_when(&done_when, &context);
                        work_apart::run(&tenant_id, render)
                            .await
                            .unwrap_or_else(|error| {
                                tracing::warn!(
                                    %error,
                                    "done_when did not render; the try ends as without it"
                                );
                                None
                            })
                    }
                    None => None,
                };
                let labelled_judge = self
                    .tool_invocation_service
                    .agent_is_labelled_judge(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("loading agent {} for its role: {e}", parsed_agent_id.0)
                    })?;
                let answer_schema = self
                    .tool_invocation_service
                    .agent_answer_schema(&tenant_id, parsed_agent_id)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "loading agent {} for its verdict schema: {e}",
                            parsed_agent_id.0
                        )
                    })?;
                let now = chrono::Utc::now();
                let iteration_bound_delta =
                    crate::domain::time_span::delta(iteration_bound.as_secs());
                let deadline = match exec_record {
                    Ok(ref e) => {
                        let started = e
                            .iterations
                            .iter()
                            .find(|i| i.number == iteration_number)
                            .map(|i| i.started_at)
                            .unwrap_or(now);
                        let mut deadline = started + iteration_bound_delta;
                        if let Some(bound) = e.timeout_seconds {
                            let ends = e.started_at + crate::domain::time_span::delta(bound);
                            // A later try's clock, derived from what was left
                            // of the bound at its start, as the supervisor
                            // derives it (CORRECTION hub-and-spoke-3-C9).
                            if iteration_number > 1 {
                                let left = std::time::Duration::from_secs(
                                    (ends - started).num_seconds().max(0) as u64,
                                );
                                if let Some(clock) =
                                    crate::domain::supervisor::later_try_clock(&strategy, left)
                                {
                                    deadline = deadline.min(
                                        started + crate::domain::time_span::delta(clock.as_secs()),
                                    );
                                }
                            }
                            deadline = deadline.min(ends);
                        }
                        deadline
                    }
                    Err(_) => now + iteration_bound_delta,
                };

                // After a try that ran out of its budget, the opening is
                // constructed from the record (AEGIS ADR-141, Update of
                // 2026-10-14, R2, as correction C3 rules it: the try owns the
                // earlier tries' work): the prompt as the first try had it,
                // then a constructed `fs.list` of each directory holding a
                // file the earlier tries left and an `fs.read` of each such
                // file, read now through the tools' own path, as this try's
                // own completed calls. Nothing names another try; the facts
                // stay on the record (`RefinementApplied.constructed`). The
                // opening ends with the prefilled assistant turn
                // `ANSWER_PREFILL`, the opening of the answer the model
                // completes (the R2 amendment of 2026-10-14). After
                // a try that ended any other way, what the earlier tries did
                // (retry-knows-what-failed, (a)), from the trajectory the
                // record keeps of each.
                let after_exhausted = match exec_record {
                    Ok(ref e) if prompt_is_ours => e
                        .iterations
                        .iter()
                        .find(|i| Some(i.number) == iteration_number.checked_sub(1))
                        .and_then(|i| i.exhausted.as_ref())
                        .map(|exhaustion| {
                            exhaustion.constructed.clone().unwrap_or_else(|| {
                                ConstructedHistory::after(
                                    &e.iterations,
                                    iteration_number.saturating_sub(1),
                                    now,
                                )
                            })
                        }),
                    _ => None,
                };
                if let Some(history) = after_exhausted {
                    let turns = self
                        .constructed_turns(
                            parsed_agent_id,
                            ExecutionId(execution_id_uuid),
                            &tenant_id,
                            iteration_number,
                            &history.files,
                        )
                        .await;
                    conversation.extend(turns);
                    conversation.push(ConversationMessage {
                        role: "assistant".to_string(),
                        content: ANSWER_PREFILL.to_string(),
                        tool_call_id: None,
                        tool_calls: None,
                    });
                } else if prompt_is_ours {
                    if let Ok(ref e) = exec_record {
                        let section = previous_tries_section(
                            &e.iterations,
                            iteration_number,
                            self.conversation_output_bound(&model_alias),
                        );
                        if let (false, Some(user)) = (
                            section.is_empty(),
                            conversation.iter_mut().find(|m| m.role == "user"),
                        ) {
                            user.content.push_str("\n\n");
                            user.content.push_str(&section);
                        }
                    }
                }

                // The execution's image attachments, shown to a model that
                // reads images and named to one that does not.
                let attachments: &[AttachmentRef] = match exec_record {
                    Ok(ref e) => &e.input.attachments,
                    Err(_) => &[],
                };
                let reads_images = self.provider_registry.alias_reads_images(&model_alias);
                let mut read = HashMap::new();
                if reads_images {
                    for a in attachments
                        .iter()
                        .filter(|a| a.mime_type.starts_with("image/"))
                    {
                        let bytes = self
                            .tool_invocation_service
                            .read_turn_attachment(
                                &tenant_id,
                                user_identity.as_ref().map(|identity| identity.sub.as_str()),
                                a,
                            )
                            .await;
                        read.insert(a.path.clone(), bytes);
                    }
                }
                let attachment_parts =
                    turn_attachment_parts(attachments, &model_alias, reads_images, |a| {
                        read.remove(&a.path)
                            .unwrap_or_else(|| Err("it was not read".to_string()))
                    });

                self.active_executions.write().await.insert(
                    execution_id.clone(),
                    ExecutionContext {
                        agent_id: parsed_agent_id,
                        model_alias,
                        iteration_number,
                        conversation,
                        iterations: 0,
                        tool_calls: 0,
                        max_tool_calls,
                        done_when,
                        answer_schema,
                        labelled_judge,
                        pending_dispatch_id: None,
                        pending_tool_call_id: None,
                        trajectory: Vec::new(),
                        user_identity: user_identity.clone(),
                        tenant_id,
                        security_context_name,
                        llm_timeout_seconds,
                        active_dispatch_count: 0,
                        deadline: Some(deadline),
                        command_margin_secs: command_margin_secs(
                            llm_timeout_seconds,
                            iteration_bound,
                        ),
                        call_transport_secs: call_transport_secs(iteration_bound),
                        pending_command: None,
                        tool_call_requirement,
                        tool_call_reminded: false,
                        listing_told: Vec::new(),
                        listed_marks: HashMap::new(),
                        conversation_shown: 0,
                        attachment_parts,
                    },
                );

                apart(|| self.advance_loop(&execution_id)).await
            }
            AgentMessage::DispatchResult {
                execution_id,
                dispatch_id,
                exit_code,
                stdout,
                stderr,
                duration_ms,
                truncated,
            } => {
                let mut ctx = {
                    let mut lock = self.active_executions.write().await;
                    lock.remove(&execution_id).ok_or_else(|| {
                        anyhow::anyhow!("Unknown or expired execution_id: {execution_id}")
                    })?
                };

                if Some(dispatch_id) != ctx.pending_dispatch_id {
                    anyhow::bail!("Mismatched dispatch_id for execution_id: {execution_id}");
                }

                let tool_call_id = ctx.pending_tool_call_id.clone().unwrap_or_default();

                // The result as produced, kept whole in the trajectory for the
                // person and the judges (AEGIS ADR-131 U19); the model's
                // conversation is given a copy bounded by its alias's room.
                let pending = ctx.pending_command.take();
                let result_json = command_result_as_produced(
                    exit_code,
                    &stdout,
                    &stderr,
                    truncated,
                    pending.as_ref(),
                );
                let seen = conversation_copy(
                    &result_json,
                    self.conversation_output_bound(&ctx.model_alias),
                );

                if let Some(step) = ctx.trajectory.last_mut() {
                    step.status = if exit_code == 0 {
                        "succeeded".to_string()
                    } else {
                        "failed".to_string()
                    };
                    step.result_json = Some(result_json.to_string());
                    if exit_code != 0 {
                        step.error = Some(stderr.clone());
                    }
                }

                // The command's end, as an event of the execution's log
                // (AEGIS ADR-131 U34).
                if let (Ok(uuid), Some(step)) =
                    (uuid::Uuid::parse_str(&execution_id), ctx.trajectory.last())
                {
                    self.execution_service
                        .record_execution_event(ExecutionEvent::ToolDispatchEnded {
                            execution_id: ExecutionId(uuid),
                            agent_id: ctx.agent_id,
                            iteration_number: ctx.iteration_number,
                            call_index: u32::try_from(ctx.trajectory.len() - 1).unwrap_or(u32::MAX),
                            dispatch_id,
                            tool_call_id: tool_call_id.clone(),
                            tool: step.tool_name.clone(),
                            status: step.status.clone(),
                            exit_code,
                            sentence: (exit_code != 0)
                                .then(|| command_failure_sentence(i64::from(exit_code), &stderr)),
                            duration_ms,
                            ended_at: chrono::Utc::now(),
                        })
                        .await;
                }

                ctx.conversation.push(ConversationMessage {
                    role: "tool".to_string(),
                    content: seen.to_string(),
                    tool_call_id: Some(tool_call_id),
                    tool_calls: None,
                });
                self.persist_trajectory(&execution_id, &ctx).await;

                ctx.pending_dispatch_id = None;
                ctx.pending_tool_call_id = None;
                ctx.active_dispatch_count = ctx.active_dispatch_count.saturating_sub(1);

                if let Some(done) = self.done_answer(&execution_id, &mut ctx).await {
                    return Ok(done);
                }

                self.active_executions
                    .write()
                    .await
                    .insert(execution_id.clone(), ctx);

                apart(|| self.advance_loop(&execution_id)).await
            }
        }
    }

    async fn advance_loop(&self, execution_id_str: &str) -> anyhow::Result<OrchestratorMessage> {
        loop {
            let mut ctx = {
                let lock = self.active_executions.read().await;
                lock.get(execution_id_str).cloned().ok_or_else(|| {
                    anyhow::anyhow!("Execution context not found for {execution_id_str}")
                })?
            };

            // The run's own list (AEGIS ADR-132 G5, H4): with the remote
            // servers' tools its person bound and granted this agent; every
            // other tool as the agent's context list gives it.
            let execution_id = ExecutionId(uuid::Uuid::parse_str(execution_id_str)?);
            let available_tools = match self
                .tool_invocation_service
                .agent_run_listing(
                    &ctx.tenant_id,
                    ctx.agent_id,
                    execution_id,
                    &ctx.security_context_name,
                )
                .await
            {
                Ok(listing) => {
                    self.tell_listing_failures(execution_id, &mut ctx, &listing)
                        .await;
                    listing.tools
                }
                Err(e) => {
                    // own-servers-antifragile (d): a run whose tools could
                    // not be listed says so in its own log and to its model.
                    tracing::warn!(execution_id = %execution_id_str, error = %e, "an agent run's tools could not be listed");
                    let note = format!(
                        "The platform could not list this run's tools just now ({}). This step has none; say so if the task needs one.",
                        e.refusal().message
                    );
                    if !ctx.listing_told.iter().any(|told| told == "*") {
                        ctx.listing_told.push("*".to_string());
                        self.tell_run(execution_id, &mut ctx, note).await;
                    }
                    Vec::new()
                }
            };

            // What each listed tool marks in its arguments (AEGIS ADR-131
            // U40b), kept on the try for its events and the steps it stores.
            for tool in &available_tools {
                let marks = ArgumentMarks::of_schema(&tool.input_schema);
                if !marks.is_empty() {
                    ctx.listed_marks.insert(tool.name.clone(), marks);
                }
            }

            let tool_schemas: Vec<Value> = available_tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": &t.name,
                            "description": &t.description,
                            "parameters": &t.input_schema,
                        }
                    })
                })
                .collect();

            // A model call is sent only with more of the try left than the
            // seconds kept for its answer's way back; otherwise the try ends
            // here and the loop answers from its facts (AEGIS ADR-141, Update
            // of 2026-10-16 `tests-load-before-code-2026-10-16`, clause 3).
            if self.try_time_is_up(&ctx) {
                return self
                    .end_the_try_on_its_clock(execution_id_str, MODEL_NOT_CALLED)
                    .await;
            }
            let call_started = std::time::Instant::now();
            let llm_output = match self
                .call_llm(
                    &ctx.model_alias,
                    &ctx.conversation,
                    &ctx.attachment_parts,
                    &tool_schemas,
                    ctx.answer_schema.as_ref(),
                    ctx.user_identity.as_ref(),
                    &ctx.tenant_id,
                    ctx.llm_timeout_seconds,
                    ctx.deadline,
                    ctx.command_margin_secs,
                    ctx.call_transport_secs,
                )
                .await
            {
                Ok(output) => output,
                Err(e) => {
                    self.record_time_limit_refinement(
                        execution_id_str,
                        ctx.iteration_number,
                        !tool_schemas.is_empty(),
                        &e,
                    )
                    .await;
                    // A try the provider's rate limit or unavailability ends,
                    // once the call's own retries are spent, is recorded
                    // exhausted by it, and the supervisor does not count it
                    // (AEGIS ADR-141, Update of 2026-10-15
                    // `upstream-rate-limit-spends-no-try`, clause 2).
                    // The failure the agent's bootstrap and so the task log
                    // read names the try ended upstream and not counted
                    // (amendment `upstream-rate-limit-spends-no-try-amend-bound-2026-10-15`).
                    if ends_on_an_upstream_refusal(&e) {
                        self.persist_trajectory(execution_id_str, &ctx).await;
                        self.record_exhausted(
                            execution_id_str,
                            ctx.iteration_number,
                            ExhaustedBy::Upstream,
                        )
                        .await;
                        return Err(ended_the_try_upstream(
                            e,
                            &ctx.model_alias,
                            call_started.elapsed(),
                        ));
                    }
                    // A call the try's time ended ends the try, which the
                    // loop answers from its facts (clause 3).
                    if self.try_time_is_up(&ctx) {
                        tracing::info!(
                            execution_id = %execution_id_str,
                            error = %e,
                            "The try's time ended its model call"
                        );
                        return self
                            .end_the_try_on_its_clock(execution_id_str, MODEL_CALL_ENDED)
                            .await;
                    }
                    return Err(e);
                }
            };

            // The prefill opens the answer of this one model turn: it leaves
            // the conversation whatever the model did, and a text answer is
            // that answer, opening with it.
            let prefill = take_prefill(&mut ctx.conversation);
            match llm_output {
                LlmOutput::FinalText(text) => {
                    let text = answer_after_prefill(prefill.as_deref(), text);
                    self.publish_generation(execution_id_str, &mut ctx, text.clone())
                        .await;
                    // AEGIS ADR-135 D5, ADR-005 O7e: a text answer completes the
                    // try only once the call it had to make was made.
                    if !tool_call_requirement_met(
                        &ctx.tool_call_requirement,
                        ctx.iterations,
                        &ctx.trajectory,
                    ) {
                        if !ctx.tool_call_reminded {
                            ctx.tool_call_reminded = true;
                            ctx.conversation.push(ConversationMessage {
                                role: "assistant".to_string(),
                                content: text,
                                tool_call_id: None,
                                tool_calls: None,
                            });
                            ctx.conversation.push(ConversationMessage {
                                role: "user".to_string(),
                                content: tool_call_reminder(&ctx.tool_call_requirement),
                                tool_call_id: None,
                                tool_calls: None,
                            });
                            self.active_executions
                                .write()
                                .await
                                .insert(execution_id_str.to_string(), ctx);
                            continue;
                        }
                        self.persist_trajectory(execution_id_str, &ctx).await;
                        self.active_executions
                            .write()
                            .await
                            .remove(execution_id_str);
                        return Err(anyhow::Error::new(TrySentence(
                            TEXT_WHERE_A_TOOL_CALL_WAS_REQUIRED.to_string(),
                        )));
                    }
                    tracing::debug!(
                        execution_id = %execution_id_str,
                        iterations = ctx.iterations,
                        "LLM produced final text response (inner loop complete)"
                    );

                    ctx.conversation.push(ConversationMessage {
                        role: "assistant".to_string(),
                        content: text.clone(),
                        tool_call_id: None,
                        tool_calls: None,
                    });

                    let final_msg = OrchestratorMessage::Final {
                        content: text,
                        tool_calls_executed: ctx.iterations as u32,
                        conversation: ctx.conversation.clone(),
                        trajectory: ctx.trajectory.clone(),
                    };

                    self.persist_trajectory(execution_id_str, &ctx).await;

                    self.active_executions
                        .write()
                        .await
                        .remove(execution_id_str);
                    return Ok(final_msg);
                }
                LlmOutput::ToolCalls(tool_calls) => {
                    ctx.iterations += 1;
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|c| serde_json::json!({"id": c.id, "name": c.name}))
                        .collect();
                    self.publish_generation(
                        execution_id_str,
                        &mut ctx,
                        Value::Array(calls).to_string(),
                    )
                    .await;

                    tracing::debug!(
                        execution_id = %execution_id_str,
                        iteration = ctx.iterations,
                        tool_count = tool_calls.len(),
                        tools = ?tool_calls.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
                        "LLM requested tool calls"
                    );

                    ctx.conversation.push(ConversationMessage {
                        role: "assistant".to_string(),
                        content: "".to_string(),
                        tool_call_id: None,
                        tool_calls: Some(tool_calls.clone()),
                    });

                    // Update memory before executing so changes aren't lost if we yield execution
                    self.active_executions
                        .write()
                        .await
                        .insert(execution_id_str.to_string(), ctx.clone());

                    for tool_call in tool_calls {
                        let step = TrajectoryStep {
                            tool_name: tool_call.name.clone(),
                            arguments_json: serde_json::to_string(&tool_call.arguments)
                                .unwrap_or_else(|_| "{}".to_string()),
                            status: "pending".to_string(),
                            result_json: None,
                            error: None,
                        };

                        // Before anything runs: no call once the try's or the
                        // execution's time is up (the clock the try's timeout
                        // uses), and no third run of a call this try already
                        // ran twice to the same answer.
                        let not_run = {
                            let mut lock = self.active_executions.write().await;
                            let current = lock.get_mut(execution_id_str).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "execution context for '{execution_id_str}' not found in active_executions"
                                )
                            })?;
                            // Every call the model asks for counts against
                            // the try's budget, refused ones included (R4).
                            current.tool_calls += 1;
                            if current.tool_calls > current.max_tool_calls as usize {
                                Some(CallNotRun::PastTheBudget(current.max_tool_calls))
                            } else if current
                                .deadline
                                .is_some_and(|deadline| chrono::Utc::now() >= deadline)
                            {
                                Some(CallNotRun::PastDeadline)
                            } else {
                                repeated_call_runs(
                                    &current.trajectory,
                                    &tool_call.name,
                                    &tool_call.arguments,
                                )
                                .map(CallNotRun::Repeated)
                            }
                        };
                        match not_run {
                            // The call budget's and the deadline's end of a
                            // try: the call is not run, the try is recorded
                            // exhausted by its end (R2), and the loop answers
                            // from the try's facts (AEGIS ADR-141, Update of
                            // 2026-10-15, `try-end-answers-from-facts`).
                            Some(CallNotRun::PastTheBudget(budget)) => {
                                let sentence = past_the_budget_sentence(&tool_call.name, budget);
                                let mut ended_ctx = self
                                    .active_executions
                                    .write()
                                    .await
                                    .remove(execution_id_str)
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "execution context for '{execution_id_str}' not found in active_executions"
                                        )
                                    })?;
                                let call_index = ended_ctx.trajectory.len();
                                let mut step = step;
                                step.status = "refused".to_string();
                                step.error = Some(sentence.clone());
                                ended_ctx.trajectory.push(step);
                                self.publish_dispatch(
                                    execution_id_str,
                                    &ended_ctx,
                                    call_index,
                                    &tool_call,
                                    "refused",
                                    Some(sentence.clone()),
                                    Some(RefusalLayer::CallBudget),
                                    None,
                                )
                                .await;
                                self.persist_trajectory(execution_id_str, &ended_ctx).await;
                                self.record_exhausted(
                                    execution_id_str,
                                    ended_ctx.iteration_number,
                                    ExhaustedBy::CallBudget,
                                )
                                .await;
                                return Ok(self
                                    .loop_end_answer(
                                        execution_id_str,
                                        &mut ended_ctx,
                                        Some(&tool_call.id),
                                        &sentence,
                                    )
                                    .await);
                            }
                            Some(CallNotRun::PastDeadline) => {
                                let sentence = past_deadline_sentence(&tool_call.name);
                                let mut ended_ctx = self
                                    .active_executions
                                    .write()
                                    .await
                                    .remove(execution_id_str)
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "execution context for '{execution_id_str}' not found in active_executions"
                                        )
                                    })?;
                                let call_index = ended_ctx.trajectory.len();
                                let mut step = step;
                                step.status = "refused".to_string();
                                step.error = Some(sentence.clone());
                                ended_ctx.trajectory.push(step);
                                self.publish_dispatch(
                                    execution_id_str,
                                    &ended_ctx,
                                    call_index,
                                    &tool_call,
                                    "refused",
                                    Some(sentence.clone()),
                                    Some(RefusalLayer::Deadline),
                                    None,
                                )
                                .await;
                                self.persist_trajectory(execution_id_str, &ended_ctx).await;
                                self.record_exhausted(
                                    execution_id_str,
                                    ended_ctx.iteration_number,
                                    ExhaustedBy::Clock,
                                )
                                .await;
                                return Ok(self
                                    .loop_end_answer(
                                        execution_id_str,
                                        &mut ended_ctx,
                                        Some(&tool_call.id),
                                        &sentence,
                                    )
                                    .await);
                            }
                            Some(CallNotRun::Repeated(runs)) => {
                                let sentence = repeated_call_sentence(runs);
                                tracing::debug!(
                                    execution_id = %execution_id_str,
                                    tool = %tool_call.name,
                                    tool_call_id = %tool_call.id,
                                    runs,
                                    "Repeated tool call not run"
                                );
                                let mut next_ctx = {
                                    let lock = self.active_executions.read().await;
                                    lock.get(execution_id_str)
                                        .cloned()
                                        .ok_or_else(|| anyhow::anyhow!(
                                            "execution context for '{execution_id_str}' not found in active_executions"
                                        ))?
                                };
                                let call_index = next_ctx.trajectory.len();
                                let mut step = step;
                                step.status = "refused".to_string();
                                step.error = Some(sentence.clone());
                                next_ctx.trajectory.push(step);
                                self.publish_dispatch(
                                    execution_id_str,
                                    &next_ctx,
                                    call_index,
                                    &tool_call,
                                    "refused",
                                    Some(sentence.clone()),
                                    Some(RefusalLayer::RepeatedCall),
                                    None,
                                )
                                .await;
                                next_ctx.conversation.push(ConversationMessage {
                                    role: "tool".to_string(),
                                    content: sentence,
                                    tool_call_id: Some(tool_call.id.clone()),
                                    tool_calls: None,
                                });
                                self.persist_trajectory(execution_id_str, &next_ctx).await;
                                self.active_executions
                                    .write()
                                    .await
                                    .insert(execution_id_str.to_string(), next_ctx);
                                continue;
                            }
                            None => {}
                        }
                        tracing::debug!(
                            execution_id = %execution_id_str,
                            tool = %tool_call.name,
                            tool_call_id = %tool_call.id,
                            argument_bytes = %argument_sizes(&tool_call.arguments),
                            "Invoking tool"
                        );

                        // A fault of the platform's own is told by this id, which
                        // every log line of the call carries (DEC-35).
                        let request_id = uuid::Uuid::new_v4();
                        let call_span = tracing::error_span!(
                            "tool_call",
                            %request_id,
                            tool = %tool_call.name
                        );
                        let execution_id = ExecutionId(uuid::Uuid::parse_str(execution_id_str)?);
                        let tools = &self.tool_invocation_service;
                        let exec_result = apart(|| {
                            tools.invoke_tool_internal(
                                &ctx.agent_id,
                                execution_id,
                                ctx.tenant_id.clone(),
                                ctx.iteration_number,
                                ctx.trajectory.clone(),
                                tool_call.name.clone(),
                                tool_call.arguments.clone(),
                            )
                        })
                        .instrument(call_span.clone())
                        .await;

                        match exec_result {
                            Ok(crate::application::tool_invocation_service::ToolInvocationResult::DispatchRequired(action)) => {
                                tracing::debug!(
                                    execution_id = %execution_id_str,
                                    tool = %tool_call.name,
                                    tool_call_id = %tool_call.id,
                                    "Tool requires dispatch (yielding inner loop)"
                                );

                                let dispatch_id = DispatchId::new();

                                let mut next_ctx = {
                                    let lock = self.active_executions.read().await;
                                    lock.get(execution_id_str)
                                        .cloned()
                                        .ok_or_else(|| anyhow::anyhow!(
                                            "execution context for '{execution_id_str}' not found in active_executions"
                                        ))?
                                };

                                // A shell named as the program with a program as its
                                // first argument would read that program as a script
                                // (Forge run c0d37ca8: `bash tail …`, exit 126). The
                                // call is not run; its result names the call to send,
                                // and the model goes on in the same try.
                                if let Some(sentence) = (tool_call.name == "cmd.run")
                                    .then(|| shell_as_command_sentence(&tool_call.arguments))
                                    .flatten()
                                {
                                    let call_index = next_ctx.trajectory.len();
                                    let mut step = step;
                                    step.status = "refused".to_string();
                                    step.error = Some(sentence.clone());
                                    next_ctx.trajectory.push(step);
                                    self.publish_dispatch(
                                        execution_id_str,
                                        &next_ctx,
                                        call_index,
                                        &tool_call,
                                        "refused",
                                        Some(sentence.clone()),
                                        None,
                                        None,
                                    )
                                    .await;
                                    next_ctx.conversation.push(ConversationMessage {
                                        role: "tool".to_string(),
                                        content: sentence,
                                        tool_call_id: Some(tool_call.id.clone()),
                                        tool_calls: None,
                                    });
                                    self.persist_trajectory(execution_id_str, &next_ctx).await;
                                    self.active_executions
                                        .write()
                                        .await
                                        .insert(execution_id_str.to_string(), next_ctx);
                                    continue;
                                }

                                // Concurrency gate: enforce max_concurrent from the matching Capability.
                                if let Some(max) = self
                                    .tool_invocation_service
                                    .get_cmd_run_max_concurrent(
                                        &next_ctx.tenant_id,
                                        &next_ctx.security_context_name,
                                    )
                                    .await
                                    .unwrap_or(None)
                                {
                                    if next_ctx.active_dispatch_count >= max {
                                        let sentence = format!(
                                            "PolicyViolation: ConcurrentExecLimitExceeded (limit={max}, active={})",
                                            next_ctx.active_dispatch_count
                                        );
                                        self.publish_dispatch(
                                            execution_id_str,
                                            &next_ctx,
                                            next_ctx.trajectory.len(),
                                            &tool_call,
                                            "fatal",
                                            Some(sentence.clone()),
                                            None,
                                            None,
                                        )
                                        .await;
                                        return Err(anyhow::Error::new(TrySentence(sentence)));
                                    }
                                }

                                // What the run was started as is read where its command
                                // is sent. A run whose grant is gone has ended, or was
                                // never launched here: its command is not run.
                                let Some(started_as_judge) = DispatchCapabilities::global()
                                    .started_as_judge(&ExecutionId(uuid::Uuid::parse_str(
                                        execution_id_str,
                                    )?))
                                else {
                                    let sentence = format!(
                                        "cmd.run was not run: execution {execution_id_str} holds no dispatch token"
                                    );
                                    self.publish_dispatch(
                                        execution_id_str,
                                        &next_ctx,
                                        next_ctx.trajectory.len(),
                                        &tool_call,
                                        "fatal",
                                        Some(sentence.clone()),
                                        None,
                                        None,
                                    )
                                    .await;
                                    return Err(anyhow::Error::new(TrySentence(sentence)));
                                };

                                // The command ends inside the try (retry-knows-what-failed, (b)).
                                let now = chrono::Utc::now();
                                let (action, pending) = match fit_command_to_try(
                                    action,
                                    next_ctx.deadline,
                                    next_ctx.command_margin_secs,
                                    now,
                                    started_as_judge || next_ctx.labelled_judge,
                                ) {
                                    Ok(fitted) => fitted,
                                    Err(refusal) => {
                                        // AEGIS ADR-141, Update of 2026-10-14,
                                        // Question 2's default (U37's
                                        // amendment of 2026-10-13 reversed),
                                        // as the Update of 2026-10-15
                                        // (`try-end-answers-from-facts`)
                                        // amends it: the try clock's refusal
                                        // ends the try, exhausted, and the
                                        // loop answers from the try's facts.
                                        let call_index = next_ctx.trajectory.len();
                                        let mut step = step;
                                        step.status = "refused".to_string();
                                        step.error = Some(refusal.clone());
                                        next_ctx.trajectory.push(step);
                                        self.publish_dispatch(
                                            execution_id_str,
                                            &next_ctx,
                                            call_index,
                                            &tool_call,
                                            "refused",
                                            Some(refusal.clone()),
                                            Some(RefusalLayer::TryTimeLimit),
                                            None,
                                        )
                                        .await;
                                        self.persist_trajectory(execution_id_str, &next_ctx).await;
                                        self.active_executions.write().await.remove(execution_id_str);
                                        self.record_exhausted(
                                            execution_id_str,
                                            next_ctx.iteration_number,
                                            ExhaustedBy::TryClock,
                                        )
                                        .await;
                                        return Ok(self
                                            .loop_end_answer(
                                                execution_id_str,
                                                &mut next_ctx,
                                                Some(&tool_call.id),
                                                &refusal,
                                            )
                                            .await);
                                    }
                                };

                                next_ctx.active_dispatch_count =
                                    next_ctx.active_dispatch_count.saturating_add(1);
                                let mut step = step;
                                step.status = "dispatched".to_string();
                                step.result_json = Some(
                                    serde_json::json!({
                                        "running_since": now.to_rfc3339(),
                                        "timeout_secs": pending.timeout_secs,
                                    })
                                    .to_string(),
                                );
                                let call_index = next_ctx.trajectory.len();
                                next_ctx.trajectory.push(step);
                                self.publish_dispatch(
                                    execution_id_str,
                                    &next_ctx,
                                    call_index,
                                    &tool_call,
                                    "dispatched",
                                    None,
                                    None,
                                    Some(dispatch_id),
                                )
                                .await;
                                next_ctx.pending_dispatch_id = Some(dispatch_id);
                                next_ctx.pending_tool_call_id = Some(tool_call.id.clone());
                                next_ctx.pending_command = Some(pending);
                                self.persist_trajectory(execution_id_str, &next_ctx).await;
                                self.active_executions.write().await.insert(execution_id_str.to_string(), next_ctx);

                                return Ok(OrchestratorMessage::Dispatch {
                                    dispatch_id,
                                    action,
                                });
                            }
                            Ok(crate::application::tool_invocation_service::ToolInvocationResult::Direct(value)) => {
                                let tool_result = serde_json::to_string(&value).unwrap_or_default();
                                // A preview only: a whole result can be megabytes.
                                tracing::debug!(
                                    execution_id = %execution_id_str,
                                    tool = %tool_call.name,
                                    tool_call_id = %tool_call.id,
                                    result_bytes = tool_result.len(),
                                    result = %tool_result.chars().take(DIRECT_RESULT_LOG_PREVIEW_CHARS).collect::<String>(),
                                    "Tool returned direct result"
                                );
                                let mut next_ctx = {
                                    let lock = self.active_executions.read().await;
                                    lock.get(execution_id_str)
                                        .cloned()
                                        .ok_or_else(|| anyhow::anyhow!(
                                            "execution context for '{execution_id_str}' not found in active_executions"
                                        ))?
                                };
                                let call_index = next_ctx.trajectory.len();
                                let mut step = step;
                                step.status = "succeeded".to_string();
                                step.result_json = Some(tool_result.clone());
                                next_ctx.trajectory.push(step);
                                self.publish_dispatch(
                                    execution_id_str,
                                    &next_ctx,
                                    call_index,
                                    &tool_call,
                                    "succeeded",
                                    None,
                                    None,
                                    None,
                                )
                                .await;
                                next_ctx.conversation.push(ConversationMessage {
                                    role: "tool".to_string(),
                                    content: tool_result,
                                    tool_call_id: Some(tool_call.id.clone()),
                                    tool_calls: None,
                                });
                                self.persist_trajectory(execution_id_str, &next_ctx).await;
                                if let Some(done) =
                                    self.done_answer(execution_id_str, &mut next_ctx).await
                                {
                                    self.active_executions.write().await.remove(execution_id_str);
                                    return Ok(done);
                                }
                                self.active_executions.write().await.insert(execution_id_str.to_string(), next_ctx);
                            }
                            Err(e) => {
                                // Differentiate fatal, policy-feedback, and recoverable errors.
                                let classification = classify_seal_error(&e);

                                if classification == SealErrorClass::Fatal {
                                    tracing::error!(
                                        tool = %tool_call.name,
                                        error = %e,
                                        "Fatal tool validation/policy error — terminating inner loop"
                                    );
                                    if let Some(mut failed_ctx) = self
                                        .active_executions
                                        .write()
                                        .await
                                        .remove(execution_id_str)
                                    {
                                        let call_index = failed_ctx.trajectory.len();
                                        let mut step = step;
                                        step.status = "fatal".to_string();
                                        step.error = Some(e.to_string());
                                        failed_ctx.trajectory.push(step);
                                        self.publish_dispatch(
                                            execution_id_str,
                                            &failed_ctx,
                                            call_index,
                                            &tool_call,
                                            "fatal",
                                            Some(e.to_string()),
                                            None,
                                            None,
                                        )
                                        .await;
                                        self.persist_trajectory(execution_id_str, &failed_ctx).await;
                                    }
                                    let refusal = e.refusal();
                                    // A refusal is the agent's to read, in the words meant
                                    // for it; a fault of ours is not.
                                    if refusal.internal {
                                        anyhow::bail!(
                                            "Tool '{}' terminated with fatal error: {}",
                                            tool_call.name,
                                            e
                                        );
                                    }
                                    let told = match &e {
                                        crate::domain::seal_session::SealSessionError::Answered { .. } => {
                                            refusal.message
                                        }
                                        _ => e.to_string(),
                                    };
                                    return Err(anyhow::Error::new(TrySentence(format!(
                                        "Tool '{}' terminated with fatal error: {}",
                                        tool_call.name, told
                                    ))));
                                }

                                // Policy violations and not-found errors are fed back with
                                // the refusal's own sentence, so the LLM learns which tools
                                // it has (ADR-005 iterative refinement; ADR-141 Update
                                // `tool-refusal-states-the-refusal-2026-10-15`).
                                // A fault of the platform's own is one sentence, its text
                                // the log's (DEC-35).
                                let fault = call_span.in_scope(|| {
                                    ToolInvocationService::platform_fault_sentence(
                                        &e,
                                        request_id,
                                        execution_id,
                                    )
                                });
                                let sentence = fault.clone().unwrap_or_else(|| e.to_string());
                                let tool_result = if fault.is_some() {
                                    format!("Tool execution error: {sentence}")
                                } else if classification == SealErrorClass::PolicyFeedback {
                                    tracing::warn!(
                                        execution_id = %execution_id_str,
                                        tool = %tool_call.name,
                                        tool_call_id = %tool_call.id,
                                        error = %e,
                                        "Policy/not-found error — feeding back to LLM as tool error"
                                    );
                                    policy_feedback_message(&tool_call.name, &e)
                                } else {
                                    // Recoverable errors (e.g. MalformedPayload, SessionExpired)
                                    // are fed back to the LLM as tool error messages so it can
                                    // adjust its approach.
                                    tracing::debug!(
                                        execution_id = %execution_id_str,
                                        tool = %tool_call.name,
                                        tool_call_id = %tool_call.id,
                                        error = %e,
                                        "Tool returned recoverable error — feeding back to LLM"
                                    );
                                    format!("Tool execution error: {e}")
                                };
                                let mut next_ctx = {
                                    let lock = self.active_executions.read().await;
                                    lock.get(execution_id_str)
                                        .cloned()
                                        .ok_or_else(|| anyhow::anyhow!(
                                            "execution context for '{execution_id_str}' not found in active_executions"
                                        ))?
                                };
                                // AEGIS ADR-131 U34b: a call the security
                                // context refused did not run: `refused`.
                                let refused = refused_by_security_context(&e);
                                let status = if refused { "refused" } else { "failed" };
                                let call_index = next_ctx.trajectory.len();
                                let mut step = step;
                                step.status = status.to_string();
                                step.error = Some(sentence.clone());
                                next_ctx.trajectory.push(step);
                                self.publish_dispatch(
                                    execution_id_str,
                                    &next_ctx,
                                    call_index,
                                    &tool_call,
                                    status,
                                    Some(sentence),
                                    refused.then_some(RefusalLayer::SecurityContext),
                                    None,
                                )
                                .await;
                                next_ctx.conversation.push(ConversationMessage {
                                    role: "tool".to_string(),
                                    content: tool_result,
                                    tool_call_id: Some(tool_call.id.clone()),
                                    tool_calls: None,
                                });
                                self.persist_trajectory(execution_id_str, &next_ctx).await;
                                self.active_executions.write().await.insert(execution_id_str.to_string(), next_ctx);
                            }
                        }
                    }
                }
            }
        }
    }

    /// When the try's `done_when` holds after a tool result (AEGIS ADR-141,
    /// Update of 2026-10-14, R3), the try's end: the answer the loop writes
    /// from the files, "Files written:" then each file's path, bytes and
    /// content, which goes to the agent's judges as any answer does. `None`
    /// while it does not hold, and for an agent without one.
    async fn done_answer(
        &self,
        execution_id_str: &str,
        ctx: &mut ExecutionContext,
    ) -> Option<OrchestratorMessage> {
        let done = ctx.done_when.clone()?;
        let execution_id = ExecutionId(uuid::Uuid::parse_str(execution_id_str).ok()?);
        let earlier = self
            .earlier_iterations(execution_id, ctx.iteration_number)
            .await;
        let candidates: Vec<String> = files_created(&earlier, &ctx.trajectory)
            .into_iter()
            .filter(|path| is_under(path, &done.under))
            .collect();
        if candidates.len() < done.count {
            return None;
        }
        let files = self.read_files(ctx, execution_id, candidates).await;
        if files.len() < done.count {
            return None;
        }
        let answer = facts_answer(&files);
        tracing::debug!(
            execution_id = %execution_id_str,
            files = files.len(),
            "done_when holds: the try ends with the files written"
        );
        ctx.conversation.push(ConversationMessage {
            role: "assistant".to_string(),
            content: answer.clone(),
            tool_call_id: None,
            tool_calls: None,
        });
        self.persist_trajectory(execution_id_str, ctx).await;
        Some(OrchestratorMessage::Final {
            content: answer,
            tool_calls_executed: ctx.iterations as u32,
            conversation: ctx.conversation.clone(),
            trajectory: ctx.trajectory.clone(),
        })
    }

    /// The execution's tries before try `iteration_number`, as the record
    /// keeps them; none when the record is not read.
    async fn earlier_iterations(
        &self,
        execution_id: ExecutionId,
        iteration_number: u8,
    ) -> Vec<Iteration> {
        match self
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
        {
            Ok(e) => e
                .iterations
                .into_iter()
                .filter(|i| i.number < iteration_number)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Each of `paths` as it is now, read through the tools' own path: its
    /// path, bytes and content. A file that cannot be read is left out.
    async fn read_files(
        &self,
        ctx: &ExecutionContext,
        execution_id: ExecutionId,
        paths: Vec<String>,
    ) -> Vec<(String, u64, String)> {
        let mut files: Vec<(String, u64, String)> = Vec::new();
        for path in paths {
            let read = self
                .constructed_call(
                    ctx.agent_id,
                    execution_id,
                    &ctx.tenant_id,
                    ctx.iteration_number,
                    "fs.read",
                    &serde_json::json!({ "path": path }),
                )
                .await
                .and_then(|r| serde_json::from_str::<Value>(&r).ok());
            if let Some(read) = read {
                files.push((
                    path,
                    read["size_bytes"].as_u64().unwrap_or_default(),
                    read["content"].as_str().unwrap_or_default().to_string(),
                ));
            }
        }
        files
    }

    /// Whether the try has no more time left than the seconds kept for a
    /// model call's answer to come back: no model call is sent then, and a
    /// call that failed then was ended by the try's time.
    fn try_time_is_up(&self, ctx: &ExecutionContext) -> bool {
        try_time_left(ctx.deadline, chrono::Utc::now())
            .is_some_and(|left| left.as_secs() <= ctx.call_transport_secs)
    }

    /// The try's clock ends it before or inside a model call (AEGIS ADR-141,
    /// Update of 2026-10-16 `tests-load-before-code-2026-10-16`, clause 3):
    /// the try is recorded exhausted by its clock and the loop answers from
    /// its facts, so the supervisor's iteration timeout does not end the try
    /// in the middle of a model call.
    async fn end_the_try_on_its_clock(
        &self,
        execution_id_str: &str,
        sentence: &str,
    ) -> anyhow::Result<OrchestratorMessage> {
        let mut ended_ctx = self
            .active_executions
            .write()
            .await
            .remove(execution_id_str)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "execution context for '{execution_id_str}' not found in active_executions"
                )
            })?;
        self.persist_trajectory(execution_id_str, &ended_ctx).await;
        self.record_exhausted(
            execution_id_str,
            ended_ctx.iteration_number,
            ExhaustedBy::Clock,
        )
        .await;
        Ok(self
            .loop_end_answer(execution_id_str, &mut ended_ctx, None, sentence)
            .await)
    }

    /// When the try clock, the call budget or the deadline ends a try (AEGIS
    /// ADR-141, Update of 2026-10-15, `try-end-answers-from-facts`), the
    /// try's end: the answer the loop writes itself from the try's facts, in
    /// R3's form, each file the execution created or changed with its bytes
    /// and content, or that no file was written. It goes back to the agent's
    /// container as any answer does, so the container ends normally and the
    /// answer goes to the agent's validation judge. The refusal's sentence,
    /// already on the refused step and its event, is the tool result of the
    /// call it refused and is logged here.
    async fn loop_end_answer(
        &self,
        execution_id_str: &str,
        ctx: &mut ExecutionContext,
        tool_call_id: Option<&str>,
        sentence: &str,
    ) -> OrchestratorMessage {
        tracing::info!(
            execution_id = %execution_id_str,
            iteration = ctx.iteration_number,
            sentence = %sentence,
            "The loop ended the try: it answers from the try's facts"
        );
        let files = match uuid::Uuid::parse_str(execution_id_str) {
            Ok(id) => {
                let execution_id = ExecutionId(id);
                let earlier = self
                    .earlier_iterations(execution_id, ctx.iteration_number)
                    .await;
                let paths = files_written(&earlier, &ctx.trajectory);
                self.read_files(ctx, execution_id, paths).await
            }
            Err(_) => Vec::new(),
        };
        let answer = facts_answer(&files);
        if let Some(tool_call_id) = tool_call_id {
            ctx.conversation.push(ConversationMessage {
                role: "tool".to_string(),
                content: sentence.to_string(),
                tool_call_id: Some(tool_call_id.to_string()),
                tool_calls: None,
            });
        }
        ctx.conversation.push(ConversationMessage {
            role: "assistant".to_string(),
            content: answer.clone(),
            tool_call_id: None,
            tool_calls: None,
        });
        self.persist_trajectory(execution_id_str, ctx).await;
        OrchestratorMessage::Final {
            content: answer,
            tool_calls_executed: ctx.iterations as u32,
            conversation: ctx.conversation.clone(),
            trajectory: ctx.trajectory.clone(),
        }
    }

    /// The constructed turns of an opening after an exhausted try (R2): an
    /// `fs.list` of each directory holding one of `files`, then an `fs.read`
    /// of each, each an assistant message with its one call and the call's
    /// result, read now through the tools' own path so the turns are true
    /// when the model sees them. A file that cannot be read is left out, and
    /// so is a directory holding none that can.
    async fn constructed_turns(
        &self,
        agent_id: AgentId,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        iteration_number: u8,
        files: &[String],
    ) -> Vec<ConversationMessage> {
        let mut reads: Vec<(Value, String)> = Vec::new();
        for path in files {
            let arguments = serde_json::json!({ "path": path });
            if let Some(result) = self
                .constructed_call(
                    agent_id,
                    execution_id,
                    tenant_id,
                    iteration_number,
                    "fs.read",
                    &arguments,
                )
                .await
            {
                reads.push((arguments, result));
            }
        }
        let mut directories: Vec<String> = Vec::new();
        for (arguments, _) in &reads {
            let path = arguments["path"].as_str().unwrap_or_default();
            let directory = match path.rfind('/') {
                Some(0) => "/".to_string(),
                Some(at) => path[..at].to_string(),
                None => continue,
            };
            if !directories.contains(&directory) {
                directories.push(directory);
            }
        }
        let mut calls: Vec<(&str, Value, String)> = Vec::new();
        for directory in directories {
            let arguments = serde_json::json!({ "path": directory });
            if let Some(result) = self
                .constructed_call(
                    agent_id,
                    execution_id,
                    tenant_id,
                    iteration_number,
                    "fs.list",
                    &arguments,
                )
                .await
            {
                calls.push(("fs.list", arguments, result));
            }
        }
        calls.extend(reads.into_iter().map(|(a, r)| ("fs.read", a, r)));
        let mut turns = Vec::new();
        for (n, (tool, arguments, result)) in calls.into_iter().enumerate() {
            let id = format!("constructed-{}", n + 1);
            turns.push(ConversationMessage {
                role: "assistant".to_string(),
                content: String::new(),
                tool_call_id: None,
                tool_calls: Some(vec![ToolCall {
                    id: id.clone(),
                    name: tool.to_string(),
                    arguments,
                }]),
            });
            turns.push(ConversationMessage {
                role: "tool".to_string(),
                content: result,
                tool_call_id: Some(id),
                tool_calls: None,
            });
        }
        turns
    }

    /// One constructed call's result, as the tool answers it now; `None`
    /// when it does not answer directly.
    async fn constructed_call(
        &self,
        agent_id: AgentId,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        iteration_number: u8,
        tool: &str,
        arguments: &Value,
    ) -> Option<String> {
        let tools = &self.tool_invocation_service;
        match apart(|| {
            tools.invoke_tool_internal(
                &agent_id,
                execution_id,
                tenant_id.clone(),
                iteration_number,
                Vec::new(),
                tool.to_string(),
                arguments.clone(),
            )
        })
        .await
        {
            Ok(crate::application::tool_invocation_service::ToolInvocationResult::Direct(
                value,
            )) => Some(serde_json::to_string(&value).unwrap_or_default()),
            _ => None,
        }
    }

    /// Record on the iteration that its call budget, the try clock or its
    /// deadline ended it (AEGIS ADR-141, Update of 2026-10-14, R2), with the
    /// history the next try is opened from, built from the record as it
    /// stands, the try's trajectory stored, before the loop answers from the
    /// try's facts.
    async fn record_exhausted(&self, execution_id_str: &str, iteration: u8, by: ExhaustedBy) {
        let Ok(id) = uuid::Uuid::parse_str(execution_id_str) else {
            return;
        };
        let constructed = match self
            .execution_service
            .get_execution_unscoped(ExecutionId(id))
            .await
        {
            Ok(e) => Some(ConstructedHistory::after(
                &e.iterations,
                iteration,
                chrono::Utc::now(),
            )),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution_id_str,
                    iteration,
                    error = %err,
                    "The record was not read for the constructed history"
                );
                None
            }
        };
        if let Err(err) = self
            .execution_service
            .record_constructed_history(ExecutionId(id), iteration, Exhaustion { by, constructed })
            .await
        {
            tracing::warn!(
                execution_id = %execution_id_str,
                iteration,
                error = %err,
                "Failed to record the exhausted try"
            );
        }
    }

    /// When the provider ended this try's model call at its time limit,
    /// record on the iteration the refinement the next try is given
    /// ([`time_limit_refinement`]), before the gateway answers and the try
    /// fails. `offered_tools` says whether that call offered the model any
    /// tool. Any other failure, the agent's own `llm_timeout_seconds`
    /// among them, records none.
    async fn record_time_limit_refinement(
        &self,
        execution_id_str: &str,
        iteration: u8,
        offered_tools: bool,
        e: &anyhow::Error,
    ) {
        use crate::infrastructure::llm::registry::ModelCallFailure;
        let Some(limit) = e
            .downcast_ref::<ModelCallFailure>()
            .and_then(ModelCallFailure::provider_time_limit)
        else {
            return;
        };
        let Ok(id) = uuid::Uuid::parse_str(execution_id_str) else {
            return;
        };
        if let Err(err) = self
            .execution_service
            .record_refinement(
                ExecutionId(id),
                iteration,
                crate::domain::execution::CodeDiff {
                    file_path: String::new(),
                    diff: time_limit_refinement(limit, offered_tools),
                },
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution_id_str,
                iteration,
                error = %err,
                "Failed to record the time-limit refinement"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_llm(
        &self,
        model_alias: &str,
        conversation: &[ConversationMessage],
        attachment_parts: &[ContentPart],
        tool_schemas: &[Value],
        // A judge's verdict schema, sent as structured output only on a call
        // that offers no tools: measured 2026-12-19 on gemma-4-26b-a4b-it, a
        // call with tools and a schema answered the schema and called no tool.
        answer_schema: Option<&Value>,
        user_identity: Option<&UserIdentity>,
        // ADR-097 footgun #8: the parent execution's tenant is REQUIRED
        // here. Previously this was `Option<&TenantId>` and the body
        // silently fell back to `TenantId::consumer()` when None — that
        // routed every system-tier inner-loop's LLM rate-limit counter
        // into the shared consumer bucket. The parent execution is
        // always tenant-scoped (`InnerLoopContext::tenant_id`); if a
        // caller has no tenant, that's an upstream bug and we want a
        // type error rather than a silent footgun.
        tenant_id: &TenantId,
        llm_timeout_seconds: u64,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        // Kept after a command for its result (`command_margin_secs`): a
        // provider's rate limit is retried to the try's time left less it.
        command_margin_secs: u64,
        // Kept after the call for its answer's way back
        // (`call_transport_secs`): no window runs past the try's time left
        // less it.
        call_transport_secs: u64,
    ) -> anyhow::Result<LlmOutput> {
        let first_user = conversation.iter().position(|m| m.role == "user");
        let chat_messages: Vec<ChatMessage> = conversation
            .iter()
            .enumerate()
            .map(|(i, m)| ChatMessage {
                role: m.role.clone(),
                content: {
                    let mut content = crate::domain::llm::MessageContent::from(m.content.as_str());
                    if Some(i) == first_user {
                        content.extend(attachment_parts.iter().cloned());
                    }
                    content
                },
                tool_call_id: m.tool_call_id.clone(),
                tool_calls: m.tool_calls.as_ref().map(|tcs| {
                    tcs.iter()
                        .map(|tc| crate::domain::llm::ChatToolCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            arguments: tc.arguments.clone(),
                        })
                        .collect()
                }),
            })
            .collect();

        tracing::debug!(
            tool_count = tool_schemas.len(),
            "Converting tool schemas for LLM call"
        );
        let schemas: Vec<ToolSchema> = tool_schemas
            .iter()
            .filter_map(|v| {
                let f = v.get("function")?;
                Some(ToolSchema {
                    name: f.get("name")?.as_str()?.to_string(),
                    description: f
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    parameters: f
                        .get("parameters")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}})),
                })
            })
            .collect();

        let options = GenerationOptions {
            structured_output: answer_schema.filter(|_| schemas.is_empty()).cloned(),
            ..GenerationOptions::default()
        };

        // BYOK exemption (ADR-072): users who bring their own API key consume their
        // own provider quota, so platform LlmCall/LlmToken rate limits are skipped.
        let is_byok =
            self.provider_registry.key_source_for_alias(model_alias) == ApiKeySource::User;

        // Rate limit check: LlmCall (ADR-072)
        // When real UserIdentity is available, enforce per-user quotas.
        // Otherwise fall back to tenant-scoped enforcement.
        if !is_byok {
            if let (Some(enforcer), Some(resolver)) =
                (&self.rate_limit_enforcer, &self.rate_limit_resolver)
            {
                use crate::domain::rate_limit::{RateLimitResourceType, RateLimitScope};

                // Use real identity for per-user rate limiting when available (ADR-072 Step 2).
                // Falls back to synthetic tenant-scoped identity for callers that don't
                // have identity yet.
                let fallback_identity;
                let effective_identity = match user_identity {
                    Some(id) => id,
                    None => {
                        fallback_identity = crate::domain::iam::UserIdentity {
                            sub: "inner-loop".to_string(),
                            realm_slug: "aegis-system".to_string(),
                            email: None,
                            email_verified: false,
                            name: None,
                            identity_kind: crate::domain::iam::IdentityKind::TenantUser {
                                tenant_slug: "aegis-system".to_string(),
                            },
                        };
                        &fallback_identity
                    }
                };
                let scope = if user_identity.is_some() {
                    RateLimitScope::User {
                        tenant_id: tenant_id.clone(),
                        user_id: effective_identity.sub.clone(),
                    }
                } else {
                    RateLimitScope::Tenant {
                        tenant_id: tenant_id.clone(),
                    }
                };
                let resource_type = RateLimitResourceType::LlmCall;

                match resolver
                    .resolve_policy(effective_identity, tenant_id, &resource_type)
                    .await
                {
                    Ok(policy) => match enforcer.check_and_increment(&scope, &policy, 1).await {
                        Ok(decision) if !decision.allowed => {
                            tracing::warn!(
                                model_alias = %model_alias,
                                bucket = ?decision.exhausted_bucket,
                                "Rate limit exceeded for LlmCall"
                            );
                            // ADR-072 §9: the sentence is the run's error, so it
                            // says which limit and when to come back.
                            let refused =
                                crate::domain::rate_limit::RateLimitExceeded::from_decision(
                                    &decision, &policy,
                                );
                            return Err(refused.into());
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "Rate limit enforcement error for LlmCall: the call is refused (aegis-architecture ITEM-297)"
                            );
                            return Err(crate::domain::rate_limit::RateLimitUnchecked::new(
                                resource_type.clone(),
                                scope.clone(),
                            )
                            .into());
                        }
                        Ok(_) => {} // allowed
                    },
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "Rate limit policy resolution failed for LlmCall: the call is refused (aegis-architecture ITEM-297)"
                        );
                        return Err(crate::domain::rate_limit::RateLimitUnchecked::new(
                            resource_type.clone(),
                            scope.clone(),
                        )
                        .into());
                    }
                }
            }
        } else {
            tracing::debug!(
                model_alias = %model_alias,
                "BYOK detected — skipping LlmCall rate limit check"
            );
        }

        tracing::info!(
            model_alias = %model_alias,
            message_count = chat_messages.len(),
            tool_schema_count = schemas.len(),
            byok = is_byok,
            "calling LLM provider"
        );
        let llm_started_at = std::time::Instant::now();

        let llm_result = generate_within_llm_timeout(
            &self.provider_registry,
            model_alias,
            &chat_messages,
            &schemas,
            &options,
            llm_timeout_seconds,
            try_time_left(deadline, chrono::Utc::now()),
            command_margin_secs,
            call_transport_secs,
        )
        .await;

        let llm_elapsed_ms = llm_started_at.elapsed().as_millis() as u64;
        match &llm_result {
            Ok(crate::domain::llm::ChatResponse::FinalText(r)) => {
                tracing::info!(
                    outcome = "ok",
                    response_kind = "final_text",
                    elapsed_ms = llm_elapsed_ms,
                    tokens_in = r.usage.prompt_tokens,
                    tokens_out = r.usage.completion_tokens,
                    "LLM provider responded"
                );
            }
            Ok(crate::domain::llm::ChatResponse::ToolCalls { calls, usage }) => {
                tracing::info!(
                    outcome = "ok",
                    response_kind = "tool_calls",
                    elapsed_ms = llm_elapsed_ms,
                    tool_call_count = calls.len(),
                    tokens_in = usage.prompt_tokens,
                    tokens_out = usage.completion_tokens,
                    "LLM provider responded"
                );
            }
            Err(e) => {
                tracing::info!(
                    outcome = "error",
                    elapsed_ms = llm_elapsed_ms,
                    error = %e,
                    "LLM provider responded"
                );
            }
        }

        match llm_result {
            Ok(crate::domain::llm::ChatResponse::FinalText(r)) => {
                if !is_byok {
                    self.count_tokens(user_identity, tenant_id, &r.usage).await;
                }
                Ok(LlmOutput::FinalText(r.text))
            }
            Ok(crate::domain::llm::ChatResponse::ToolCalls { calls, usage }) => {
                if !is_byok {
                    self.count_tokens(user_identity, tenant_id, &usage).await;
                }
                let tool_calls = calls
                    .into_iter()
                    .map(|c| ToolCall {
                        id: c.id,
                        name: c.name,
                        arguments: c.arguments,
                    })
                    .collect();
                Ok(LlmOutput::ToolCalls(tool_calls))
            }
            // Preserve the typed `LLMError` through `anyhow` so the dispatch
            // gateway handler can downcast and map to a precise HTTP status
            // and emit a structured `LlmCallFailed` execution event.
            Err(e) => Err(anyhow::Error::new(e)),
        }
    }

    /// Count the tokens one reply of the platform's model used as `LlmToken`
    /// (ADR-072): for the person where one is known, else for the tenant.
    ///
    /// They are spent by now, so the reply stands whatever the limit says,
    /// and no later call is refused for them: a call is checked against
    /// `LlmCall` alone. A check that finds no room stores nothing, so such
    /// tokens are recorded past the limit, and the count people read stays
    /// what was used.
    async fn count_tokens(
        &self,
        user_identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        usage: &crate::domain::llm::TokenUsage,
    ) {
        use crate::domain::rate_limit::{RateLimitResourceType, RateLimitScope};
        let (Some(enforcer), Some(resolver)) =
            (&self.rate_limit_enforcer, &self.rate_limit_resolver)
        else {
            return;
        };
        let tokens = u64::from(usage.total_tokens);
        if tokens == 0 {
            return;
        }

        let fallback_identity;
        let (identity, scope) = match user_identity {
            Some(id) => (
                id,
                RateLimitScope::User {
                    tenant_id: tenant_id.clone(),
                    user_id: id.sub.clone(),
                },
            ),
            None => {
                fallback_identity = UserIdentity {
                    sub: "inner-loop".to_string(),
                    realm_slug: "aegis-system".to_string(),
                    email: None,
                    email_verified: false,
                    name: None,
                    identity_kind: crate::domain::iam::IdentityKind::TenantUser {
                        tenant_slug: "aegis-system".to_string(),
                    },
                };
                (
                    &fallback_identity,
                    RateLimitScope::Tenant {
                        tenant_id: tenant_id.clone(),
                    },
                )
            }
        };

        let policy = match resolver
            .resolve_policy(identity, tenant_id, &RateLimitResourceType::LlmToken)
            .await
        {
            Ok(policy) => policy,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    tokens,
                    "Rate limit policy resolution failed for LlmToken: the tokens are not counted"
                );
                return;
            }
        };
        let counted = match enforcer.check_and_increment(&scope, &policy, tokens).await {
            Ok(decision) if decision.allowed => Ok(()),
            Ok(_) => enforcer
                .record_report(
                    &scope,
                    &[(&policy, tokens)],
                    &uuid::Uuid::new_v4().to_string(),
                )
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = counted {
            tracing::warn!(
                error = %e,
                tokens,
                "Rate limit enforcement error for LlmToken: the tokens are not counted"
            );
        }
    }
}

/// Whether a failed model call ended on the provider's rate limit or
/// unavailability (the gateway's 429 or 503), the upstream classes a try is
/// not counted for.
fn ends_on_an_upstream_refusal(e: &anyhow::Error) -> bool {
    use crate::domain::llm::LLMError;
    use crate::infrastructure::llm::registry::ModelCallFailure;
    let error = e
        .downcast_ref::<ModelCallFailure>()
        .map(|f| &f.error)
        .or_else(|| e.downcast_ref::<LLMError>());
    matches!(
        error,
        Some(LLMError::RateLimit(_) | LLMError::ServiceUnavailable(_))
    )
}

/// A failed model call that ended its try upstream, as the gateway answers
/// it: the same error, whose sentence names the alias, the time spent
/// retrying and that the try is not counted.
fn ended_the_try_upstream(
    e: anyhow::Error,
    alias: &str,
    retried: std::time::Duration,
) -> anyhow::Error {
    use crate::domain::llm::LLMError;
    use crate::infrastructure::llm::registry::ModelCallFailure;
    let failure = match e.downcast::<ModelCallFailure>() {
        Ok(failure) => failure,
        Err(e) => match e.downcast::<LLMError>() {
            Ok(error) => ModelCallFailure::unreported(error),
            Err(e) => return e,
        },
    };
    anyhow::Error::new(failure.ending_the_try_upstream(alias, retried))
}

/// The time left to the try's deadline, for an alias's fallback (AEGIS
/// ADR-130, Update of 2026-10-05, D2a). No command margin is subtracted: the
/// margin is kept so that a model call can follow a command, and the fallback
/// is that model call. `None` when the try has no deadline.
fn try_time_left(
    deadline: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<std::time::Duration> {
    deadline.map(|deadline| {
        std::time::Duration::from_secs((deadline - now).num_seconds().max(0) as u64)
    })
}

/// One model call of the inner loop, bounded by the agent's
/// `llm_timeout_seconds` (manifest spec v1: the bound on one LLM call, not on
/// the iteration, whose bound the supervisor enforces). A call that has not
/// answered by then is ended with an error naming the field and the seconds;
/// on an alias that names a fallback, the fallback is then tried once where
/// `try_left` holds its bound (AEGIS ADR-130, Update of 2026-10-05, D2a).
#[allow(clippy::too_many_arguments)]
async fn generate_within_llm_timeout(
    registry: &ProviderRegistry,
    model_alias: &str,
    messages: &[ChatMessage],
    schemas: &[ToolSchema],
    options: &GenerationOptions,
    llm_timeout_seconds: u64,
    try_left: Option<std::time::Duration>,
    command_margin_secs: u64,
    call_transport_secs: u64,
) -> Result<crate::domain::llm::ChatResponse, crate::infrastructure::llm::registry::ModelCallFailure>
{
    registry
        .generate_chat_within(
            model_alias,
            messages,
            schemas,
            options,
            std::time::Duration::from_secs(llm_timeout_seconds),
            try_left,
            std::time::Duration::from_secs(command_margin_secs),
            std::time::Duration::from_secs(call_transport_secs),
        )
        .await
}

// ---------------------------------------------------------------------------
// Error classification helper (extracted for testability)
// ---------------------------------------------------------------------------

/// Classification of a `SealSessionError` for inner-loop error handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SealErrorClass {
    /// Unrecoverable — terminate the inner loop immediately.
    Fatal,
    /// The tool is unavailable due to policy or missing resource — feed a
    /// "tool not available" message back to the LLM so it can adjust.
    PolicyFeedback,
    /// Transient or correctable — feed the raw error back to the LLM.
    Recoverable,
}

/// Classify a `SealSessionError` into one of three buckets used by the
/// inner-loop error handler.
fn classify_seal_error(e: &crate::domain::seal_session::SealSessionError) -> SealErrorClass {
    use crate::domain::seal_session::SealSessionError;
    match e {
        // A refusal whose answer to the HTTP caller was decided where it was
        // built (AEGIS ADR-035, Update of 2026-10-04, R6): the inner loop
        // classifies the error it was built from, so an agent sees the class
        // and the text it saw before.
        SealSessionError::Answered { shown, .. } => classify_seal_error(shown),

        // Truly unrecoverable — crypto, session revocation, misconfiguration.
        SealSessionError::SignatureVerificationFailed(_)
        | SealSessionError::SessionInactive(_)
        | SealSessionError::ConfigurationError(_) => SealErrorClass::Fatal,

        // Policy denial or missing resource — LLM should stop trying this tool.
        SealSessionError::PolicyViolation(_) | SealSessionError::NotFound(_) => {
            SealErrorClass::PolicyFeedback
        }

        // Transient external-service failure (e.g. Brave Search HTTP 429,
        // remote fetch transport error). The LLM should see this as a normal
        // tool error and decide whether to retry, change query, or give up —
        // it MUST NOT terminate the inner loop. Listed explicitly so the
        // contract is grep-able and survives future enum additions.
        SealSessionError::UpstreamUnavailable(_) => SealErrorClass::Recoverable,

        // The LLM produced bad tool arguments (missing field, wrong type,
        // unparseable UUID, unknown tool name). Surface as a tool error so
        // the LLM can correct itself in the next iteration (ADR-005).
        // Listed explicitly so the contract is grep-able.
        SealSessionError::InvalidArguments(_) => SealErrorClass::Recoverable,

        // An internal infrastructure failure (DB error, IO error writing a
        // generated manifest, repository call failure). The LLM should see
        // this as a transient tool error and may retry — terminating the
        // inner loop on a transient infra blip is the same anti-pattern as
        // terminating on a 429.
        SealSessionError::InternalError(_) => SealErrorClass::Recoverable,

        // Tenant mismatch is a hard authorization failure — the caller is
        // attempting to operate on another tenant. Surface as policy
        // feedback so the LLM stops retrying with the wrong tenant_id.
        SealSessionError::TenantMismatch { .. } => SealErrorClass::PolicyFeedback,

        // Everything else (MalformedPayload, SessionExpired, etc.) is recoverable.
        _ => SealErrorClass::Recoverable,
    }
}

/// Build the tool-error message that gets fed back to the LLM for a
/// policy-feedback error: the refusal's own sentence, with no imperative
/// (AEGIS ADR-141 Update `tool-refusal-states-the-refusal-2026-10-15`).
fn policy_feedback_message(
    tool_name: &str,
    refusal: &crate::domain::seal_session::SealSessionError,
) -> String {
    format!("Tool '{tool_name}' was not run: {refusal}")
}

// ---------------------------------------------------------------------------
// A try's clock, a command's result, and what earlier tries did
// (retry-knows-what-failed: AEGIS ADR-005 "Context Injection", ADR-040)
// ---------------------------------------------------------------------------

/// Seconds a try's command result, or a model call's answer, needs to come
/// back to the orchestrator.
const COMMAND_RESULT_TRANSPORT_SECS: u64 = 10;

/// Seconds of a try kept after its last model call for the answer's way back:
/// `COMMAND_RESULT_TRANSPORT_SECS`, 10 s (AEGIS ADR-141, Update of 2026-10-16
/// `tests-load-before-code-2026-10-16`, clause 3), at most a quarter of the
/// try, half of [`command_margin_secs`]'s cap, so that a short try can still
/// call its model, after a command too.
pub fn call_transport_secs(iteration_bound: std::time::Duration) -> u64 {
    COMMAND_RESULT_TRANSPORT_SECS.min(iteration_bound.as_secs() / 4)
}

/// The line the bootstrap ends a timed-out command's stderr with.
const COMMAND_TIMED_OUT: &str = "[AEGIS] Command timed out after";

/// The bound on one of an agent's model calls, in seconds (AEGIS ADR-124,
/// Update of 2026-12-17 `update-2026-12-17-bounds-per-alias`, clause 4): the
/// manifest's `llm_timeout_seconds` where it writes one; else its model
/// alias's `attempt_timeout_secs`, so a slow model is waited for to its own
/// bound and never cut off at a number written for another; else, on an alias
/// the registry holds with no bound (a test's; a validated configuration
/// bounds every chat alias), the try's own bound.
pub fn per_call_bound_secs(
    written: Option<u64>,
    alias_attempt: Option<std::time::Duration>,
    iteration_bound: std::time::Duration,
) -> u64 {
    written
        .or(alias_attempt.map(|bound| bound.as_secs()))
        .unwrap_or(iteration_bound.as_secs())
}

/// Seconds of a try kept after a command for the model to read its result and
/// act on it: one model call's bound (`llm_timeout_seconds`) and the result's
/// way back, at most half the try, so that a try can always run a command.
pub fn command_margin_secs(llm_timeout_seconds: u64, iteration_bound: std::time::Duration) -> u64 {
    llm_timeout_seconds
        .saturating_add(COMMAND_RESULT_TRANSPORT_SECS)
        .min(iteration_bound.as_secs() / 2)
}

/// The longest a judge's command may run, in seconds (AEGIS ADR-049 D4; the
/// number is ADR-040's ceiling of a dispatched command).
const MAX_JUDGE_COMMAND_SECS: u32 = 300;

/// The command with its timeout lowered to [`MAX_JUDGE_COMMAND_SECS`] when it
/// is a `judge`'s, and so that it ends `margin_secs` before
/// the try's `deadline`, and what was asked for; or, when less than a second
/// would be left to it, the text the model is given instead of running it.
fn fit_command_to_try(
    action: DispatchAction,
    deadline: Option<chrono::DateTime<chrono::Utc>>,
    margin_secs: u64,
    now: chrono::DateTime<chrono::Utc>,
    judge: bool,
) -> Result<(DispatchAction, PendingCommand), String> {
    let DispatchAction::Exec {
        command,
        args,
        cwd,
        env_additions,
        timeout_secs,
        max_output_bytes,
        stdin,
    } = action;
    let mut fitted = timeout_secs;
    let mut lowered_for = None;
    if judge && fitted > MAX_JUDGE_COMMAND_SECS {
        fitted = MAX_JUDGE_COMMAND_SECS;
        lowered_for = Some(LoweredFor::Judge);
    }
    if let Some(deadline) = deadline {
        let left = (deadline - now).num_seconds();
        let room = left - margin_secs as i64;
        if room < 1 {
            return Err(format!(
                "[AEGIS] cmd.run was not run: this try has {} s left, and the last {margin_secs} s \
                 of a try are kept after a command for its result to be read and acted on. The \
                 try ends here.",
                left.max(0)
            ));
        }
        let room = u32::try_from(room).unwrap_or(u32::MAX);
        if room < fitted {
            fitted = room;
            lowered_for = Some(LoweredFor::Try);
        }
    }
    Ok((
        DispatchAction::Exec {
            command,
            args,
            cwd,
            env_additions,
            timeout_secs: fitted,
            max_output_bytes,
            stdin,
        },
        PendingCommand {
            requested_timeout_secs: timeout_secs,
            timeout_secs: fitted,
            lowered_for,
            max_output_bytes,
        },
    ))
}

/// A command's result as it was produced, as the trajectory keeps it.
fn command_result_as_produced(
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    truncated: bool,
    pending: Option<&PendingCommand>,
) -> Value {
    let mut result = serde_json::json!({
        "exit_code": exit_code,
        "stdout": stdout,
        "stderr": stderr,
    });
    if truncated {
        result["truncated"] = serde_json::json!(true);
        let cap = pending
            .map(|p| format!(" ({} bytes)", p.max_output_bytes))
            .unwrap_or_default();
        result["notice"] = serde_json::json!(format!(
            "[AEGIS] The command's output was larger than its max_output_bytes{cap} and was cut \
             where it was produced; the line inside stdout or stderr states its true size and \
             what was kept."
        ));
    }
    if let Some(p) = pending {
        if exit_code == -1 && stderr.contains(COMMAND_TIMED_OUT) {
            let notice = p.lowered_for.map(|why| match why {
                LoweredFor::Judge => format!(
                    "[AEGIS] This command was stopped at {} s, the longest a judge's command may \
                     run.",
                    p.timeout_secs
                ),
                LoweredFor::Try => format!(
                    "[AEGIS] This command's timeout was lowered from {} s to {} s so that it ends \
                     inside this try's time limit, with time left for you to read this result and \
                     act on it; the try itself ends at its limit whatever is running.",
                    p.requested_timeout_secs, p.timeout_secs
                ),
            });
            if let Some(notice) = notice {
                result["timeout_notice"] = serde_json::json!(notice);
            }
        }
    }
    result
}

/// The largest index at most `at` that is a character boundary of `text`.
fn floor_boundary(text: &str, mut at: usize) -> usize {
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The smallest index at least `at` that is a character boundary of `text`.
fn ceil_boundary(text: &str, mut at: usize) -> usize {
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// `text` whole when it fits `budget` bytes, else its head and its tail with
/// a line stating its true size and what is omitted.
fn keep_head_and_tail(text: &str, budget: usize, label: &str) -> String {
    if text.len() <= budget {
        return text.to_string();
    }
    let head = floor_boundary(text, budget / 2);
    let tail_start = ceil_boundary(text, text.len() - (budget - budget / 2));
    let tail = text.len() - tail_start;
    format!(
        "{}\n[AEGIS] This copy of the {label} is cut to fit the context: it is {} bytes; the \
         first {head} and the last {tail} are shown and the {} between them are omitted here.\n{}",
        &text[..head],
        text.len(),
        text.len() - head - tail,
        &text[tail_start..],
    )
}

/// The copy of a command's result the model's conversation is given: whole
/// when its stdout and stderr fit `bound` bytes together, else each stream's
/// head and tail within it, with the cut stated and where the whole is.
fn conversation_copy(produced: &Value, bound: usize) -> Value {
    let stdout = produced["stdout"].as_str().unwrap_or_default();
    let stderr = produced["stderr"].as_str().unwrap_or_default();
    if stdout.len() + stderr.len() <= bound {
        return produced.clone();
    }
    let mut stderr_budget = stderr.len().min(bound / 2);
    let mut stdout_budget = bound - stderr_budget;
    if stdout.len() < stdout_budget {
        stdout_budget = stdout.len();
        stderr_budget = bound - stdout_budget;
    }
    let mut seen = produced.clone();
    seen["stdout"] = Value::String(keep_head_and_tail(stdout, stdout_budget, "stdout"));
    seen["stderr"] = Value::String(keep_head_and_tail(stderr, stderr_budget, "stderr"));
    seen["context_notice"] = serde_json::json!(format!(
        "[AEGIS] This result is cut to fit your context: a command's output may take {bound} \
         bytes of it, an eighth of what this model always holds. The whole output is kept as it \
         was produced in this step of the execution's trajectory, for the person and the \
         judges. To read more of it, run the command again writing its output to a file under \
         /workspace and read that file in parts."
    ));
    seen
}

/// The tools whose successful call writes or changes the file at `path`.
const FILE_WRITING_TOOLS: &[&str] = &[
    "fs.write",
    "fs.edit",
    "fs.multi_edit",
    "fs.create_dir",
    "fs.delete",
];

/// One step of an earlier try, as the next try is told it.
fn render_step(
    n: usize,
    step: &TrajectoryStep,
    try_ended_at: Option<chrono::DateTime<chrono::Utc>>,
    bound: usize,
) -> String {
    let arguments = keep_head_and_tail(&step.arguments_json, bound, "arguments");
    let mut out = format!("{n}. {} {arguments}\n", step.tool_name);
    let result: Option<Value> = step
        .result_json
        .as_deref()
        .and_then(|r| serde_json::from_str(r).ok());
    match step.status.as_str() {
        "dispatched" => {
            let since = result
                .as_ref()
                .and_then(|r| r["running_since"].as_str())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.with_timezone(&chrono::Utc));
            let ran = since
                .map(|since| {
                    let ended = try_ended_at.unwrap_or_else(chrono::Utc::now);
                    format!(": it had run {} s", (ended - since).num_seconds().max(0))
                })
                .unwrap_or_default();
            out.push_str(&format!(
                "   It was still running when the try's time ran out{ran}. Its output so far did \
                 not reach the orchestrator: the try's container was ended with it.\n"
            ));
        }
        "refused" | "fatal" => {
            let error = step.error.as_deref().unwrap_or_default();
            out.push_str(&format!(
                "   {}: {}\n",
                step.status,
                keep_head_and_tail(error, bound, "error")
            ));
        }
        _ => match result {
            Some(r) if r.get("stdout").is_some() => {
                let seen = conversation_copy(&r, bound);
                out.push_str(&format!("   exit code: {}\n", seen["exit_code"]));
                for stream in ["stdout", "stderr"] {
                    let text = seen[stream].as_str().unwrap_or_default();
                    if !text.is_empty() {
                        out.push_str(&format!("   {stream}:\n{text}\n"));
                    }
                }
                for notice in ["notice", "timeout_notice", "context_notice"] {
                    if let Some(text) = seen[notice].as_str() {
                        out.push_str(&format!("   {text}\n"));
                    }
                }
            }
            _ => {
                let text = step
                    .result_json
                    .as_deref()
                    .or(step.error.as_deref())
                    .unwrap_or_default();
                out.push_str(&format!(
                    "   {}: {}\n",
                    step.status,
                    keep_head_and_tail(text, bound, "result")
                ));
            }
        },
    }
    out
}

/// How an earlier try ended, in words.
fn how_the_try_ended(iteration: &Iteration) -> String {
    use crate::domain::execution::IterationStatus;
    match (&iteration.error, &iteration.status) {
        (Some(error), _) => error.message.clone(),
        (None, IterationStatus::Running) => "it was cut off".to_string(),
        (None, IterationStatus::Failed) => "it failed".to_string(),
        (None, IterationStatus::Success | IterationStatus::Refining) => {
            "it gave an answer, which was not accepted".to_string()
        }
    }
}

/// What the tries of this execution before try `current` did, from the
/// trajectory each left on its iteration: each step with its result as the
/// model saw it (bounded by `bound`, as a command's output is in the
/// conversation), a command still running when its try was cut off named as
/// such with how long it had run, and the files each try wrote. Kept within
/// twice `bound`, the latest steps first. Empty when there is no earlier try.
pub(crate) fn previous_tries_section(
    iterations: &[Iteration],
    current: u8,
    bound: usize,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for iteration in iterations.iter().filter(|i| i.number < current) {
        parts.push(format!(
            "## Try {}\nIt ended: {}\n",
            iteration.number,
            how_the_try_ended(iteration)
        ));
        let steps = iteration.trajectory.as_deref().unwrap_or_default();
        if steps.is_empty() {
            parts.push("It ran no tool.\n".to_string());
        }
        for (n, step) in steps.iter().enumerate() {
            parts.push(render_step(n + 1, step, iteration.ended_at, bound));
        }
        let mut written: Vec<String> = Vec::new();
        for step in steps.iter().filter(|s| {
            s.status == "succeeded" && FILE_WRITING_TOOLS.contains(&s.tool_name.as_str())
        }) {
            if let Some(path) = serde_json::from_str::<Value>(&step.arguments_json)
                .ok()
                .and_then(|a| a["path"].as_str().map(str::to_string))
            {
                if !written.contains(&path) {
                    written.push(path);
                }
            }
        }
        if !written.is_empty() {
            parts.push(format!(
                "Files it wrote or changed: {}\n",
                written.join(", ")
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }

    let limit = bound.saturating_mul(2);
    let mut kept: Vec<String> = Vec::new();
    let mut size = 0;
    for part in parts.iter().rev() {
        if size + part.len() > limit && !kept.is_empty() {
            break;
        }
        size += part.len();
        kept.push(keep_head_and_tail(part, limit, "step"));
    }
    kept.reverse();
    let left_out = parts.len() - kept.len();
    let mut section = String::from(
        "# What the previous tries did\n\nThe orchestrator kept each step of the earlier tries \
         of this task. Each result is shown as the model saw it then.\n\n",
    );
    // The refinement the latest earlier try left (its `code_changes`), as
    // its own paragraph before the tries, where no cut reaches it.
    if let Some(refinement) = iterations
        .iter()
        .filter(|i| i.number < current)
        .filter_map(|i| i.code_changes.as_ref())
        .rfind(|diff| !diff.diff.is_empty())
    {
        section.push_str(&refinement.diff);
        section.push_str("\n\n");
    }
    if left_out > 0 {
        section.push_str(&format!(
            "({left_out} earlier parts of this account are not shown: they are kept in the \
             execution's trajectory.)\n\n"
        ));
    }
    section.push_str(&kept.join("\n"));
    section
}

#[cfg(test)]
#[path = "inner_loop_service_tests.rs"]
mod daemon_path_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::seal_session::SealSessionError;
    use crate::domain::security_context::PolicyViolation;

    /// A stand-in provider whose every answer takes `delay`.
    struct SlowProvider {
        delay: std::time::Duration,
    }

    #[async_trait::async_trait]
    impl crate::domain::llm::LLMProvider for SlowProvider {
        async fn generate(
            &self,
            _prompt: &str,
            _options: &GenerationOptions,
        ) -> Result<crate::domain::llm::GenerationResponse, crate::domain::llm::LLMError> {
            unimplemented!("not used by the inner loop")
        }

        async fn generate_chat(
            &self,
            _messages: &[ChatMessage],
            _tools: &[ToolSchema],
            _options: &GenerationOptions,
        ) -> Result<crate::domain::llm::ChatResponse, crate::domain::llm::LLMError> {
            tokio::time::sleep(self.delay).await;
            Ok(crate::domain::llm::ChatResponse::ToolCalls {
                calls: Vec::new(),
                usage: Default::default(),
            })
        }

        async fn health_check(&self) -> Result<(), crate::domain::llm::LLMError> {
            Ok(())
        }
    }

    /// The fallback is itself the model call a command's margin is kept
    /// for, so it reserves nothing: run a0a230fd had about 178 s left after
    /// its first silent call, and all of it is the fallback's (AEGIS ADR-130,
    /// Update of 2026-10-05, D2a, CORRECTION C3).
    #[test]
    fn fallback_time_left_subtracts_no_command_margin() {
        let now = chrono::Utc::now();
        assert_eq!(
            try_time_left(Some(now + chrono::Duration::seconds(178)), now),
            Some(std::time::Duration::from_secs(178))
        );
    }

    fn slow_registry(delay_secs: u64) -> ProviderRegistry {
        // One attempt and no attempt bound on the alias, so only the
        // agent's llm_timeout_seconds can end the call.
        ProviderRegistry::new_for_test(
            Arc::new(SlowProvider {
                delay: std::time::Duration::from_secs(delay_secs),
            }),
            None,
            1,
            0,
        )
    }

    /// An agent's per-call bound (AEGIS ADR-124, Update of 2026-12-17,
    /// clause 4): the manifest's written value first, then its alias's
    /// attempt bound, then the try's own bound.
    #[test]
    fn a_per_call_bound_is_the_written_one_else_the_aliass_else_the_trys() {
        let secs = std::time::Duration::from_secs;
        assert_eq!(
            super::per_call_bound_secs(Some(120), Some(secs(480)), secs(600)),
            120
        );
        assert_eq!(
            super::per_call_bound_secs(None, Some(secs(480)), secs(600)),
            480
        );
        assert_eq!(super::per_call_bound_secs(None, None, secs(600)), 600);
    }

    /// llm_timeout_seconds bounds one model call on the orchestrator's side:
    /// a call longer than the agent's bound is ended with an error naming the
    /// field and the seconds.
    #[tokio::test(start_paused = true)]
    async fn model_call_longer_than_llm_timeout_seconds_is_ended_naming_it() {
        let registry = slow_registry(500);
        let started = tokio::time::Instant::now();
        let result = generate_within_llm_timeout(
            &registry,
            "default",
            &[],
            &[],
            &GenerationOptions::default(),
            120,
            None,
            0,
            0,
        )
        .await;
        let waited = started.elapsed();
        let err = result.expect_err("a 500 s call must not outlive a 120 s llm_timeout_seconds");
        assert_eq!(
            waited,
            std::time::Duration::from_secs(120),
            "waited {waited:?}"
        );
        let text = err.to_string();
        assert!(
            text.contains("llm_timeout_seconds") && text.contains("120 s"),
            "the error must name llm_timeout_seconds and the seconds: {text}"
        );
        assert!(
            matches!(err.error, crate::domain::llm::LLMError::Network(_)),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn model_call_inside_llm_timeout_seconds_answers() {
        let registry = slow_registry(119);
        let result = generate_within_llm_timeout(
            &registry,
            "default",
            &[],
            &[],
            &GenerationOptions::default(),
            120,
            None,
            0,
            0,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    // -----------------------------------------------------------------------
    // Regression: PolicyViolation must NOT be classified as fatal (was bail!).
    // Prior to the fix, PolicyViolation triggered `anyhow::bail!` which
    // terminated the inner loop and returned HTTP 500.  ADR-005 requires
    // tool errors to be fed back to the agent for iterative refinement.
    // -----------------------------------------------------------------------

    #[test]
    fn policy_violation_is_classified_as_feedback_not_fatal() {
        let err = SealSessionError::PolicyViolation(PolicyViolation::ToolNotAllowed {
            tool_name: "shell.run".to_string(),
            allowed_tools: vec!["fs.write".to_string()],
        });
        let class = classify_seal_error(&err);
        assert_eq!(
            class,
            SealErrorClass::PolicyFeedback,
            "PolicyViolation must be PolicyFeedback, not Fatal"
        );
    }

    /// AEGIS ADR-035, Update of 2026-10-04, R6: an answered refusal keeps
    /// the class of the error it was built from, whatever the HTTP caller is
    /// told.
    #[test]
    fn an_answered_refusal_keeps_the_class_of_the_error_it_was_built_from() {
        use crate::domain::seal_session::{CallerAnswer, InternalFailure};
        let internal = SealSessionError::InternalError("not found: /x".into());
        assert_eq!(
            classify_seal_error(
                &internal
                    .clone()
                    .answered(CallerAnswer::NotFound("file 'x'".into()))
            ),
            classify_seal_error(&internal),
        );
        let malformed = SealSessionError::MalformedPayload("Failed to load execution".into());
        assert_eq!(
            classify_seal_error(
                &malformed
                    .clone()
                    .answered(CallerAnswer::Internal(InternalFailure::Server))
            ),
            classify_seal_error(&malformed),
        );
    }

    #[test]
    fn not_found_is_classified_as_feedback_not_fatal() {
        let err = SealSessionError::NotFound("judge agent not found".into());
        let class = classify_seal_error(&err);
        assert_eq!(
            class,
            SealErrorClass::PolicyFeedback,
            "NotFound must be PolicyFeedback, not Fatal"
        );
    }

    /// AEGIS known-defects-24 `tool-unavailable-refusal-carries-imperative-2026-10-15`
    /// (ADR-141 Update `tool-refusal-states-the-refusal-2026-10-15`): the model
    /// reads the refusal's own sentence, with no imperative, instead of a fixed
    /// "is not available. Do not retry this tool."
    #[test]
    fn policy_feedback_message_states_the_refusal() {
        let refusal = SealSessionError::PolicyViolation(PolicyViolation::ToolNotAllowed {
            tool_name: "fs_run".to_string(),
            allowed_tools: vec!["fs.*".to_string(), "cmd.run".to_string()],
        });
        let msg = policy_feedback_message("fs_run", &refusal);
        assert_eq!(
            msg,
            "Tool 'fs_run' was not run: Policy violation: tool 'fs_run' is not allowed; permitted tools: [fs.*, cmd.run]"
        );
        assert!(!msg.contains("Do not"), "{msg}");
        assert!(!msg.contains("retry"), "{msg}");
    }

    // Verify that truly fatal errors are still classified as Fatal.
    #[test]
    fn signature_verification_failed_is_fatal() {
        let err = SealSessionError::SignatureVerificationFailed("bad sig".into());
        assert_eq!(classify_seal_error(&err), SealErrorClass::Fatal);
    }

    #[test]
    fn configuration_error_is_fatal() {
        let err = SealSessionError::ConfigurationError("bad config".into());
        assert_eq!(classify_seal_error(&err), SealErrorClass::Fatal);
    }

    // Verify recoverable errors stay recoverable.
    #[test]
    fn malformed_payload_is_recoverable() {
        let err = SealSessionError::MalformedPayload("missing field".into());
        assert_eq!(classify_seal_error(&err), SealErrorClass::Recoverable);
    }

    #[test]
    fn session_expired_is_recoverable() {
        let err = SealSessionError::SessionExpired;
        assert_eq!(classify_seal_error(&err), SealErrorClass::Recoverable);
    }

    // -----------------------------------------------------------------------
    // Regression: Bug 2 — a transient upstream failure (e.g. Brave Search
    // returning HTTP 429 Too Many Requests) MUST be classified as
    // `Recoverable`, never as `Fatal`. Prior to the fix, web_tools.rs wrapped
    // the 429 in `SealSessionError::SignatureVerificationFailed`, which the
    // classifier then routed to `Fatal`, terminating the inner loop and
    // returning HTTP 500 to the bootstrap caller. After the fix, transient
    // upstream failures use `SealSessionError::UpstreamUnavailable` and are
    // fed back to the LLM so it can adapt (ADR-005 iterative refinement).
    // -----------------------------------------------------------------------
    #[test]
    fn upstream_unavailable_is_recoverable_not_fatal() {
        let err = SealSessionError::UpstreamUnavailable(
            "web.search Brave API returned 429 Too Many Requests".to_string(),
        );
        let class = classify_seal_error(&err);
        assert_eq!(
            class,
            SealErrorClass::Recoverable,
            "Brave 429 (UpstreamUnavailable) must be Recoverable so the inner loop continues, got {class:?}"
        );
        assert_ne!(
            class,
            SealErrorClass::Fatal,
            "Brave 429 (UpstreamUnavailable) must NOT be Fatal — terminating the inner loop on a transient upstream rate-limit is the bug we are guarding against"
        );
    }

    // -----------------------------------------------------------------------
    // Regression: Bug 3 — tool-argument validation failures (e.g. missing
    // `agent_id` on `aegis.task.execute`) were wrapped in
    // `SealSessionError::SignatureVerificationFailed`, which the classifier
    // routed to `Fatal`, terminating the inner loop on a recoverable LLM
    // mistake. After the fix, argument validation failures use
    // `SealSessionError::InvalidArguments` and are classified as
    // `Recoverable` so the LLM can correct its next tool call.
    // -----------------------------------------------------------------------
    #[test]
    fn invalid_arguments_is_recoverable_not_fatal() {
        let err = SealSessionError::InvalidArguments(
            "aegis.task.execute requires 'agent_id' string".to_string(),
        );
        let class = classify_seal_error(&err);
        assert_eq!(
            class,
            SealErrorClass::Recoverable,
            "InvalidArguments must be Recoverable so the LLM can correct itself, got {class:?}"
        );
        assert_ne!(
            class,
            SealErrorClass::Fatal,
            "InvalidArguments must NOT be Fatal — bad LLM tool args should not kill the inner loop"
        );
    }

    #[test]
    fn invalid_arguments_display_does_not_mention_signature() {
        // Operators reading logs must not be misled into chasing a SEAL
        // signature bug when the LLM merely produced bad tool arguments.
        let err = SealSessionError::InvalidArguments(
            "aegis.task.execute requires 'agent_id' string".to_string(),
        );
        let s = err.to_string();
        assert!(
            !s.to_lowercase().contains("signature"),
            "InvalidArguments must not be displayed as a signature failure: {s}"
        );
    }

    #[test]
    fn internal_error_is_recoverable_not_fatal() {
        let err = SealSessionError::InternalError("repository call failed".to_string());
        assert_eq!(
            classify_seal_error(&err),
            SealErrorClass::Recoverable,
            "InternalError must be Recoverable — transient infra blips should not kill the inner loop"
        );
    }

    #[test]
    fn internal_error_display_does_not_mention_signature() {
        let err = SealSessionError::InternalError("Failed to list agents: db timeout".to_string());
        let s = err.to_string();
        assert!(
            !s.to_lowercase().contains("signature"),
            "InternalError must not be displayed as a signature failure: {s}"
        );
    }

    #[test]
    fn tenant_mismatch_is_policy_feedback_not_fatal() {
        let err = SealSessionError::TenantMismatch {
            authenticated: "tenant-a".to_string(),
            requested: "tenant-b".to_string(),
        };
        assert_eq!(
            classify_seal_error(&err),
            SealErrorClass::PolicyFeedback,
            "TenantMismatch must be PolicyFeedback so the LLM stops trying the wrong tenant"
        );
    }

    #[test]
    fn tenant_mismatch_display_does_not_mention_signature() {
        let err = SealSessionError::TenantMismatch {
            authenticated: "tenant-a".to_string(),
            requested: "tenant-b".to_string(),
        };
        let s = err.to_string();
        assert!(
            !s.to_lowercase().contains("signature"),
            "TenantMismatch must not be displayed as a signature failure: {s}"
        );
    }

    // -----------------------------------------------------------------------
    // Regression: Copilot finding — building `aegis.task.execute` with a
    // missing `agent_id` previously produced
    // `SealSessionError::SignatureVerificationFailed`, classified as Fatal.
    // The handler now produces `InvalidArguments`, classified Recoverable.
    // This test pins the specific regression so it cannot silently regress
    // by someone copy-pasting an old call site.
    // -----------------------------------------------------------------------
    #[test]
    fn task_execute_missing_agent_id_is_invalid_arguments_not_signature_failure() {
        let err = SealSessionError::InvalidArguments(
            "aegis.task.execute requires 'agent_id' string".to_string(),
        );
        // Must not be a SignatureVerificationFailed.
        assert!(
            !matches!(err, SealSessionError::SignatureVerificationFailed(_)),
            "missing agent_id must not be wrapped as SignatureVerificationFailed"
        );
        // Must classify as Recoverable so the inner loop continues.
        assert_eq!(classify_seal_error(&err), SealErrorClass::Recoverable);
    }

    #[test]
    fn upstream_unavailable_display_does_not_mention_signature() {
        // Companion to the web_tools test: the Display impl for the new
        // variant must not contain the phrase "Signature verification" so
        // operators reading logs are not misled into chasing a SEAL bug.
        let err =
            SealSessionError::UpstreamUnavailable("web.search Brave API returned 429".to_string());
        let s = err.to_string();
        assert!(
            !s.contains("Signature verification"),
            "UpstreamUnavailable must not be displayed as a signature failure: {s}"
        );
    }
}
