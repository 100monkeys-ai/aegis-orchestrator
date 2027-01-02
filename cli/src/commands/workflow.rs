// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workflow command implementations
//!
//! This module provides CLI commands for managing workflow definitions and executions.
//! Workflows enable declarative multi-agent coordination using FSM state machines.
//!
//! # Commands
//!
//! - `aegis workflow validate <file>` - Parse and validate workflow manifest
//! - `aegis workflow deploy <file> [--force]` - Deploy workflow to registry
//! - `aegis workflow run <name>` - Execute a registered workflow
//! - `aegis workflow list` - List registered workflows
//! - `aegis workflow describe <name>` - Show workflow details
//! - `aegis workflow logs <execution_id>` - Stream workflow execution logs
//! - `aegis workflow generate --input <text>` - Generate a workflow from natural language
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements internal responsibilities for workflow

use aegis_orchestrator_core::domain::run_archive::RunKind;
use anyhow::{Context, Result};
use clap::Subcommand;
use colored::Colorize;
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

use crate::commands::archived_runs::{list_archived, set_archived};
use crate::commands::builtins;
use crate::daemon::DaemonClient;
use crate::output::{render_serialized, structured_output_unsupported, OutputFormat};

const WORKFLOW_GENERATOR_WORKFLOW_NAME: &str = builtins::WORKFLOW_GENERATOR_WORKFLOW_NAME;

#[derive(Subcommand)]
pub enum WorkflowCommand {
    /// Validate a workflow manifest file
    Validate {
        /// Path to workflow manifest YAML file
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },

    /// Deploy a workflow to the registry
    Deploy {
        /// Path to workflow manifest YAML file
        #[arg(value_name = "FILE")]
        file: PathBuf,

        /// Overwrite an existing workflow with the same name/version
        #[arg(long, short = 'f')]
        force: bool,

        /// Workflow visibility scope (tenant, global). Default: tenant.
        #[arg(long, value_name = "SCOPE")]
        scope: Option<String>,

        /// Acknowledge, without a prompt, the warning of every infrastructure
        /// tool this version runs with `approval: unattended`
        #[arg(long)]
        acknowledge_warnings: bool,
    },

    /// Execute a registered workflow
    Run {
        /// Workflow name
        #[arg(value_name = "NAME")]
        name: String,

        /// Natural-language steering for this execution
        #[arg(long, value_name = "TEXT")]
        intent: Option<String>,

        /// Workflow input parameters (JSON string)
        #[arg(long, short = 'i', value_name = "JSON")]
        input: Option<String>,

        /// Individual parameters (key=value)
        #[arg(long = "param", short = 'p', value_name = "KEY=VALUE")]
        params: Vec<String>,

        /// Blackboard override dictionary (JSON/YAML string or @file)
        #[arg(long, value_name = "DICT")]
        blackboard: Option<String>,

        /// Target a specific workflow version (default: latest)
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,

        /// Follow execution logs
        #[arg(long, short = 'f')]
        follow: bool,

        /// Wait for execution to complete
        #[arg(long, short = 'w')]
        wait: bool,
    },

    /// List all registered workflows
    List {
        /// Show detailed information
        #[arg(long, short = 'l')]
        long: bool,

        /// Filter by label (key=value)
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,

        /// Filter by scope (global, tenant)
        #[arg(long, value_name = "SCOPE")]
        scope: Option<String>,

        /// Show all visible workflows (tenant + global)
        #[arg(long)]
        visible: bool,
    },

    /// Describe a workflow (show YAML definition)
    Describe {
        /// Workflow name
        #[arg(value_name = "NAME")]
        name: String,
    },

    /// Stream workflow execution logs
    Logs {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,

        /// Follow log output
        #[arg(short, long)]
        follow: bool,

        /// Show state transitions only
        #[arg(long)]
        transitions: bool,

        /// Show verbose output (execution metadata, resolved agent IDs, etc.)
        #[arg(long, short = 'v')]
        verbose: bool,

        /// Only show workflow failures
        #[arg(long)]
        errors_only: bool,
    },

    /// Archive a workflow version: it leaves your lists and no longer runs.
    /// Nothing is deleted; `unarchive` brings it back.
    Archive {
        /// Workflow name or ID
        #[arg(value_name = "NAME")]
        name: String,

        /// The version, when the workflow has several
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
    },

    /// Unarchive an archived workflow version
    Unarchive {
        /// Workflow name or ID
        #[arg(value_name = "NAME")]
        name: String,

        /// The version, when the workflow has several
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
    },

    /// List every version of a workflow, with its status and scope
    Versions {
        /// Workflow name
        #[arg(value_name = "NAME")]
        name: String,
    },

    /// Generate a workflow from natural-language input
    Generate {
        /// Natural-language workflow objective
        #[arg(long, short = 'i', value_name = "INPUT")]
        input: String,

        /// Follow generator execution logs
        #[arg(short, long)]
        follow: bool,
    },

    /// Check workflow execution status
    Status {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,
    },

    /// Send human input to a paused workflow execution
    Signal {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,

        /// Response payload to send to the waiting Human state
        #[arg(long, short = 'r', value_name = "TEXT")]
        response: String,
    },

    /// Cancel a workflow execution
    Cancel {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,
    },

    /// Remove a workflow execution
    Remove {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,
    },

    /// Promote a workflow's visibility scope
    Promote {
        /// Workflow name or ID
        #[arg(value_name = "NAME_OR_ID")]
        name_or_id: String,

        /// Target scope to promote to (tenant, global)
        #[arg(long, value_name = "SCOPE")]
        to: String,
    },

    /// Demote a workflow's visibility scope
    Demote {
        /// Workflow name or ID
        #[arg(value_name = "NAME_OR_ID")]
        name_or_id: String,

        /// Target scope to demote to (tenant)
        #[arg(long, value_name = "SCOPE")]
        to: String,
    },

    /// Manage workflow executions
    Executions {
        #[command(subcommand)]
        command: ExecutionsCommand,
    },
}

#[derive(Subcommand)]
pub enum ExecutionsCommand {
    /// List recent workflow executions
    List {
        /// Maximum number of results to return
        #[arg(long, default_value = "20")]
        limit: usize,

        /// Filter by workflow name or UUID
        #[arg(long, value_name = "NAME_OR_UUID")]
        workflow: Option<String>,

        /// Show detailed information (current state, timestamps)
        #[arg(long, short = 'l')]
        long: bool,

        /// List the archived runs of the workspace instead
        #[arg(long, conflicts_with = "workflow")]
        archived: bool,
    },

    /// Archive an execution that ended: it leaves the lists and stays
    /// readable by its id
    Archive {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,
    },

    /// Bring an archived execution back into the lists
    Unarchive {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,
    },

    /// Get workflow execution details
    #[command(alias = "status")]
    Get {
        /// Execution ID
        #[arg(value_name = "EXECUTION_ID")]
        execution_id: Uuid,
    },
}

pub async fn handle_command(
    command: WorkflowCommand,
    config_path: Option<PathBuf>,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    match command {
        WorkflowCommand::Validate { file } => validate_workflow(file, output_format).await,
        WorkflowCommand::Deploy {
            file,
            force,
            scope,
            acknowledge_warnings,
        } => {
            deploy_workflow(
                file,
                force,
                scope,
                acknowledge_warnings,
                host,
                port,
                output_format,
            )
            .await
        }
        WorkflowCommand::Run {
            name,
            intent,
            input,
            params,
            blackboard,
            version,
            follow,
            wait,
        } => {
            run_workflow(
                WorkflowRunRequest {
                    name,
                    intent,
                    input_json: input,
                    params,
                    blackboard,
                    version,
                    follow,
                    wait,
                },
                host,
                port,
                output_format,
            )
            .await
        }
        WorkflowCommand::List {
            long,
            labels,
            scope,
            visible,
        } => list_workflows(long, labels, scope, visible, host, port, output_format).await,
        WorkflowCommand::Describe { name } => {
            describe_workflow(name, output_format, host, port).await
        }
        WorkflowCommand::Logs {
            execution_id,
            follow,
            transitions,
            verbose,
            errors_only,
        } => {
            if output_format.is_structured() {
                structured_output_unsupported("aegis workflow logs", output_format)
            } else {
                stream_workflow_logs(
                    execution_id,
                    follow,
                    transitions,
                    verbose,
                    errors_only,
                    host,
                    port,
                )
                .await
            }
        }
        WorkflowCommand::Archive { name, version } => {
            set_workflow_status(name, version, "archived", host, port, output_format).await
        }
        WorkflowCommand::Unarchive { name, version } => {
            set_workflow_status(name, version, "active", host, port, output_format).await
        }
        WorkflowCommand::Versions { name } => {
            workflow_versions(name, host, port, output_format).await
        }
        WorkflowCommand::Generate { input, follow } => {
            generate_workflow(
                input,
                follow,
                host,
                port,
                config_path.as_ref(),
                output_format,
            )
            .await
        }
        WorkflowCommand::Promote { name_or_id, to } => {
            change_workflow_scope(name_or_id, to, "promote", host, port, output_format).await
        }
        WorkflowCommand::Demote { name_or_id, to } => {
            change_workflow_scope(name_or_id, to, "demote", host, port, output_format).await
        }
        WorkflowCommand::Executions { command } => {
            handle_executions_command(command, host, port, output_format).await
        }
        WorkflowCommand::Status { execution_id } => {
            get_workflow_execution(execution_id, host, port, output_format).await
        }
        WorkflowCommand::Signal {
            execution_id,
            response,
        } => signal_workflow_execution(execution_id, response, host, port, output_format).await,
        WorkflowCommand::Cancel { execution_id } => {
            cancel_workflow_execution(execution_id, host, port, output_format).await
        }
        WorkflowCommand::Remove { execution_id } => {
            remove_workflow_execution(execution_id, host, port, output_format).await
        }
    }
}

async fn handle_executions_command(
    command: ExecutionsCommand,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    match command {
        ExecutionsCommand::Archive { execution_id } => {
            let client = crate::auth::api_client(host, port).await?;
            set_archived(
                &client,
                RunKind::Workflow,
                execution_id,
                true,
                output_format,
            )
            .await
        }
        ExecutionsCommand::Unarchive { execution_id } => {
            let client = crate::auth::api_client(host, port).await?;
            set_archived(
                &client,
                RunKind::Workflow,
                execution_id,
                false,
                output_format,
            )
            .await
        }
        ExecutionsCommand::List {
            limit,
            archived: true,
            ..
        } => {
            let client = crate::auth::api_client(host, port).await?;
            list_archived(&client, RunKind::Workflow, limit, output_format).await
        }
        ExecutionsCommand::List {
            limit,
            workflow,
            long,
            ..
        } => list_workflow_executions(limit, workflow, long, host, port, output_format).await,
        ExecutionsCommand::Get { execution_id } => {
            get_workflow_execution(execution_id, host, port, output_format).await
        }
    }
}

// ============================================================================
// Command Implementations
// ============================================================================

#[derive(Serialize)]
struct WorkflowValidateOutput {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    states: usize,
    initial_state: String,
    terminal_states: usize,
}

#[derive(Serialize)]
struct WorkflowDeployOutput {
    name: String,
    file: String,
    force: bool,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct WorkflowRunOutput {
    name: String,
    execution_id: Uuid,
    follow: bool,
    wait: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_execution: Option<crate::daemon::client::WorkflowExecutionInfo>,
}

struct WorkflowRunRequest {
    name: String,
    intent: Option<String>,
    input_json: Option<String>,
    params: Vec<String>,
    blackboard: Option<String>,
    version: Option<String>,
    follow: bool,
    wait: bool,
}

#[derive(Serialize)]
struct WorkflowListOutput {
    count: usize,
    workflows: Vec<serde_json::Value>,
}

#[derive(Serialize)]
struct WorkflowExecutionsOutput {
    count: usize,
    executions: Vec<crate::daemon::client::WorkflowExecutionInfo>,
}

#[derive(Serialize)]
struct WorkflowExecutionMutationOutput {
    execution_id: Uuid,
    status: &'static str,
}

#[derive(Serialize)]
struct WorkflowGenerateOutput {
    workflow_name: &'static str,
    execution_id: Uuid,
    follow: bool,
    generated_workflows_root: String,
    generated_agents_root: String,
}

/// Validate a workflow manifest file.
///
/// The manifest is parsed, which checks its structure and transitions. A
/// cycle is not refused: a workflow loops by design (a refinement re-entering
/// its generator, a gate sent back), and the engine bounds every loop, each
/// state by its `max_state_visits` (5 when the manifest sets none, never over
/// 20) and each run by its `max_total_transitions` (50 by default), so every
/// state of every loop is bounded. The CLI's deploy of the built-ins holds the
/// same rule.
async fn validate_workflow(file: PathBuf, output_format: OutputFormat) -> Result<()> {
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

    if !output_format.is_structured() {
        println!("{}", "📋 Validating workflow manifest...".cyan());
        println!("   File: {}", file.display());
        println!();
    }

    // Parse manifest
    let workflow =
        WorkflowParser::parse_file(&file).context("Failed to parse workflow manifest")?;

    let terminal_count = workflow
        .spec
        .states
        .values()
        .filter(|s| s.transitions.is_empty())
        .count();

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowValidateOutput {
                name: workflow.metadata.name.clone(),
                version: workflow.metadata.version.clone(),
                description: workflow.metadata.description.clone(),
                states: workflow.spec.states.len(),
                initial_state: workflow.spec.initial_state.to_string(),
                terminal_states: terminal_count,
            },
        );
    }

    println!("{}", "✓ Workflow is valid!".green().bold());
    println!();
    println!("Workflow Details:");
    println!("  Name:        {}", workflow.metadata.name);
    if let Some(version) = &workflow.metadata.version {
        println!("  Version:     {version}");
    }
    if let Some(description) = &workflow.metadata.description {
        println!("  Description: {description}");
    }
    println!("  States:      {}", workflow.spec.states.len());
    println!("  Initial:     {}", workflow.spec.initial_state.as_str());
    println!("  Terminal:    {terminal_count} state(s)");

    Ok(())
}

/// The warnings registering this version needs acknowledged, by what
/// acknowledges each, that the person acknowledged: all of them with `--acknowledge-warnings`, else each
/// warning shown and confirmed at a terminal. Refused when one is not
/// acknowledged, or when there is no terminal to ask at.
fn acknowledge_registration_warnings(
    workflow: &aegis_orchestrator_core::domain::workflow::Workflow,
    acknowledge_all: bool,
    structured: bool,
) -> Result<Vec<String>> {
    use std::io::IsTerminal;

    let warnings = workflow.registration_warnings();
    if warnings.is_empty() {
        return Ok(Vec::new());
    }
    if acknowledge_all {
        return Ok(warnings.into_iter().map(|w| w.tool).collect());
    }
    if structured || !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "{} Deploy again with --acknowledge-warnings to register it anyway.",
            warnings
                .iter()
                .map(|w| w.sentence.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    let mut acknowledged = Vec::new();
    for warning in warnings {
        println!("{}", warning.sentence.yellow());
        let confirmed = dialoguer::Confirm::new()
            .with_prompt("Register it anyway?")
            .default(false)
            .interact()?;
        if !confirmed {
            anyhow::bail!(
                "Not registered: change the manifest, or acknowledge this warning. {}",
                warning.sentence
            );
        }
        acknowledged.push(warning.tool);
    }
    Ok(acknowledged)
}

/// Deploy a workflow to the registry
async fn deploy_workflow(
    file: PathBuf,
    force: bool,
    scope: Option<String>,
    acknowledge_warnings: bool,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    if !output_format.is_structured() {
        println!("{}", "📤 Deploying workflow...".cyan());
        println!("   File: {}", file.display());
        if force {
            println!("   Mode: overwrite existing workflow");
        }
        if let Some(ref s) = scope {
            println!("   Scope: {s}");
        }
        println!();
    }

    // First validate locally
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
    let workflow =
        WorkflowParser::parse_file(&file).context("Failed to parse workflow manifest")?;

    let workflow_name = workflow.metadata.name.clone();

    // A version that runs an infrastructure tool unattended, or gives a
    // secret to a step open to any public host, is registered with its
    // warning acknowledged: shown here once, never per run (AEGIS ADR-164,
    // Update of 2026-12-16, item 3; ADR-169, Update of 2026-12-24, item 7).
    let acknowledged = acknowledge_registration_warnings(
        &workflow,
        acknowledge_warnings,
        output_format.is_structured(),
    )?;

    // Deploy via daemon API
    let client = crate::auth::api_client(host, port).await?;
    let warnings = client
        .deploy_workflow_with_force_and_scope(&file, force, scope.as_deref(), &acknowledged)
        .await
        .context("Failed to deploy workflow")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowDeployOutput {
                name: workflow_name,
                file: file.display().to_string(),
                force,
                warnings,
            },
        );
    }

    println!("{}", "✓ Workflow deployed successfully!".green().bold());
    for warning in &warnings {
        println!("{}", warning.yellow());
    }
    println!();
    println!("  Name: {workflow_name}");
    println!("  Run:  aegis workflow run {workflow_name}");

    Ok(())
}

/// Execute a registered workflow
async fn run_workflow(
    request: WorkflowRunRequest,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    // Parse input parameters
    let mut input_params = serde_json::Map::new();

    // Parse JSON input if provided
    if let Some(json) = request.input_json {
        let parsed = parse_json_or_yaml_input(&json).await?;
        if let Some(obj) = parsed.as_object() {
            input_params.extend(obj.clone());
        } else {
            anyhow::bail!("Workflow input must be a JSON/YAML object");
        }
    }

    // Parse individual parameters
    for param in request.params {
        let parts: Vec<&str> = param.splitn(2, '=').collect();
        if parts.len() != 2 {
            anyhow::bail!("Invalid parameter format: '{param}'. Expected 'key=value'");
        }
        let key = parts[0].to_string();
        let value = parts[1].to_string();

        // Try to parse as JSON, fall back to string
        let json_value = serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value));

        input_params.insert(key, json_value);
    }

    if output_format.is_structured() && request.follow {
        return structured_output_unsupported("aegis workflow run --follow", output_format);
    }

    if !output_format.is_structured() {
        println!("{}", "🚀 Starting workflow execution...".cyan());
        println!("   Workflow: {}", request.name);
        if !input_params.is_empty() {
            println!("   Parameters:");
            for (key, value) in &input_params {
                println!("     {key}: {value}");
            }
        }
        println!();
    }

    // Start execution via daemon API
    let client = crate::auth::api_client(host, port).await?;
    let blackboard = parse_optional_object_input(request.blackboard, "workflow blackboard").await?;
    let execution_id = client
        .run_workflow(
            &request.name,
            serde_json::Value::Object(input_params),
            blackboard,
            request.version.as_deref(),
            request.intent,
        )
        .await
        .context("Failed to start workflow execution")?;

    if request.follow {
        println!("{}", "📡 Streaming logs...".cyan());
        println!();
        client
            .stream_workflow_logs(
                execution_id,
                crate::daemon::client::WorkflowLogOptions {
                    transitions_only: false,
                    errors_only: false,
                    verbose: false,
                },
            )
            .await
            .context("Failed to stream logs")?;
    } else if request.wait {
        if !output_format.is_structured() {
            println!(
                "{}",
                format!("✓ Workflow execution started: {execution_id}").green()
            );
            println!("Waiting for completion...");
        }
        let final_execution =
            wait_for_workflow_execution_completion(execution_id, &client, output_format).await?;
        if output_format.is_structured() {
            return render_serialized(
                output_format,
                &WorkflowRunOutput {
                    name: request.name,
                    execution_id,
                    follow: request.follow,
                    wait: request.wait,
                    final_execution: Some(final_execution),
                },
            );
        }
    } else if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowRunOutput {
                name: request.name,
                execution_id,
                follow: request.follow,
                wait: request.wait,
                final_execution: None,
            },
        );
    }

    println!("{}", "✓ Workflow execution started!".green().bold());
    println!();
    println!("  Execution ID: {execution_id}");
    println!("  View logs:    aegis workflow logs {execution_id}");
    println!();

    Ok(())
}

async fn parse_json_or_yaml_input(raw: &str) -> Result<serde_json::Value> {
    if let Some(path) = raw.strip_prefix('@') {
        let content = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read input file: {path}"))?;
        parse_json_or_yaml(&content)
    } else {
        parse_json_or_yaml(raw)
    }
}

async fn parse_optional_object_input(
    raw: Option<String>,
    label: &str,
) -> Result<Option<serde_json::Value>> {
    let Some(raw) = raw else {
        return Ok(None);
    };

    let parsed = if let Some(path) = raw.strip_prefix('@') {
        let content = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read {label} file: {path}"))?;
        parse_json_or_yaml(&content)?
    } else {
        parse_json_or_yaml(&raw)?
    };

    if !parsed.is_object() {
        anyhow::bail!("{label} must be a JSON/YAML object");
    }

    Ok(Some(parsed))
}

async fn wait_for_workflow_execution_completion(
    execution_id: Uuid,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<crate::daemon::client::WorkflowExecutionInfo> {
    const MAX_POLLS: u32 = 300;
    const POLL_INTERVAL: Duration = Duration::from_secs(1);

    for _ in 0..MAX_POLLS {
        let execution = client.get_workflow_execution(execution_id).await?;
        let normalized = execution.status.to_ascii_lowercase();
        if matches!(
            normalized.as_str(),
            "completed" | "failed" | "cancelled" | "canceled" | "timed_out"
        ) {
            if !output_format.is_structured() {
                println!(
                    "Workflow execution {} finished with status: {}",
                    execution.execution_id, execution.status
                );
            }
            return Ok(execution);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    anyhow::bail!("Timed out waiting for workflow execution {execution_id} to finish");
}

fn parse_json_or_yaml(input: &str) -> Result<serde_json::Value> {
    serde_json::from_str(input)
        .or_else(|_| serde_yaml::from_str(input))
        .context("Invalid JSON or YAML")
}

async fn generate_workflow(
    input: String,
    follow: bool,
    host: &str,
    port: u16,
    config_path: Option<&PathBuf>,
    output_format: OutputFormat,
) -> Result<()> {
    if output_format.is_structured() && follow {
        return structured_output_unsupported("aegis workflow generate --follow", output_format);
    }

    let templates_root = builtins::resolve_templates_root(config_path);
    let generated_root = builtins::resolve_generated_root(config_path);
    let generated_workflows_root = generated_root.join("workflows");
    let generated_agents_root = generated_root.join("agents");
    builtins::sync_generator_templates_to_disk(&templates_root)?;

    let client = crate::auth::api_client(host, port).await?;
    // Ensure built-ins are deployed (but don't force overwrite unless it's an update)
    builtins::deploy_all_builtins(&client, false).await?;

    if !output_format.is_structured() {
        println!(
            "{}",
            format!(
                "Generating workflow via built-in workflow '{WORKFLOW_GENERATOR_WORKFLOW_NAME}'..."
            )
            .cyan()
        );
    }

    let execution_id = client
        .run_workflow(
            WORKFLOW_GENERATOR_WORKFLOW_NAME,
            serde_json::json!({
                "input": input
            }),
            None,
            None,
            None,
        )
        .await
        .context("Failed to start workflow generation execution")?;

    if follow {
        client
            .stream_workflow_logs(
                execution_id,
                crate::daemon::client::WorkflowLogOptions {
                    transitions_only: false,
                    errors_only: false,
                    verbose: false,
                },
            )
            .await?;
    } else if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowGenerateOutput {
                workflow_name: WORKFLOW_GENERATOR_WORKFLOW_NAME,
                execution_id,
                follow,
                generated_workflows_root: generated_workflows_root.display().to_string(),
                generated_agents_root: generated_agents_root.display().to_string(),
            },
        );
    } else {
        println!(
            "{}",
            format!("✓ Workflow generation execution started: {execution_id}").green()
        );
        println!("Generated workflow manifests will be persisted under:");
        println!("  {}", generated_workflows_root.display());
        println!("Generated agent manifests from this flow will be persisted under:");
        println!("  {}", generated_agents_root.display());
        println!(
            "Follow generator workflow logs with:\n  aegis workflow logs {execution_id} --follow"
        );
    }

    Ok(())
}

/// List registered workflows
async fn list_workflows(
    long: bool,
    labels: Vec<String>,
    scope: Option<String>,
    visible: bool,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    let workflows = client
        .list_workflows_with_scope(scope.as_deref(), visible)
        .await
        .context("Failed to list workflows")?;

    let label_filters: Vec<(&str, &str)> = labels
        .iter()
        .filter_map(|l| {
            let parts: Vec<&str> = l.splitn(2, '=').collect();
            (parts.len() == 2).then_some((parts[0], parts[1]))
        })
        .collect();

    let workflows = workflows
        .into_iter()
        .filter(|workflow| {
            label_filters.is_empty()
                || label_filters.iter().all(|(key, value)| {
                    workflow
                        .get("labels")
                        .and_then(|l| l.get(*key))
                        .and_then(|v| v.as_str())
                        .map(|v| v == *value)
                        .unwrap_or(false)
                })
        })
        .collect::<Vec<_>>();

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowListOutput {
                count: workflows.len(),
                workflows,
            },
        );
    }

    if workflows.is_empty() {
        println!("{}", "No workflows registered.".yellow());
        println!();
        println!("Deploy a workflow:");
        println!("  aegis workflow deploy <file>");
        return Ok(());
    }

    println!("{}", "📋 Registered Workflows".cyan().bold());
    println!();

    for workflow in workflows {
        let name = workflow
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("unknown");

        if long {
            println!("{}", format!("• {name}").green().bold());
            if let Some(version) = workflow.get("version").and_then(|v| v.as_str()) {
                println!("  Version:     {version}");
            }
            if let Some(desc) = workflow.get("description").and_then(|d| d.as_str()) {
                println!("  Description: {desc}");
            }
            if let Some(scope_val) = workflow.get("scope").and_then(|s| s.as_str()) {
                println!("  Scope:       {scope_val}");
            }
            if let Some(states) = workflow.get("state_count").and_then(|s| s.as_u64()) {
                println!("  States:      {states}");
            }
            println!();
        } else {
            let scope_tag = workflow
                .get("scope")
                .and_then(|s| s.as_str())
                .unwrap_or("tenant");
            println!("• {} [{}]", name.green(), scope_tag);
        }
    }

    Ok(())
}

/// Change workflow scope (promote or demote)
async fn change_workflow_scope(
    name_or_id: String,
    to: String,
    direction: &str,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    if !output_format.is_structured() {
        let action = if direction == "promote" {
            "Promoting"
        } else {
            "Demoting"
        };
        println!(
            "{}",
            format!("🔄 {action} workflow '{name_or_id}' to scope '{to}'...").cyan()
        );
        println!();
    }

    let client = crate::auth::api_client(host, port).await?;
    let result = client
        .change_workflow_scope(&name_or_id, &to)
        .await
        .context("Failed to change workflow scope")?;

    if output_format.is_structured() {
        return render_serialized(output_format, &result);
    }

    let previous = result
        .get("previous_scope")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let new_scope = result
        .get("new_scope")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let action_past = if direction == "promote" {
        "promoted"
    } else {
        "demoted"
    };
    println!(
        "{}",
        format!("✓ Workflow '{name_or_id}' {action_past}: {previous} → {new_scope}")
            .green()
            .bold()
    );

    Ok(())
}

/// List recent workflow executions
async fn list_workflow_executions(
    limit: usize,
    workflow: Option<String>,
    long: bool,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    let workflow_id = match workflow {
        Some(ref raw) if Uuid::parse_str(raw).is_ok() => Some(Uuid::parse_str(raw)?),
        Some(raw) => client
            .lookup_workflow(&raw)
            .await
            .with_context(|| format!("Failed to resolve workflow '{raw}'"))?,
        None => None,
    };
    let executions = client
        .list_workflow_executions(limit, workflow_id)
        .await
        .context("Failed to list workflow executions")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowExecutionsOutput {
                count: executions.len(),
                executions,
            },
        );
    }

    if executions.is_empty() {
        println!("{}", "No workflow executions found.".yellow());
        println!();
        println!("Run a workflow with:");
        println!("  aegis workflow run <name>");
        return Ok(());
    }

    println!("{}", "📋 Workflow Executions".cyan().bold());
    println!();

    for execution in executions {
        let execution_id = execution.execution_id;
        let status = execution.status.as_str();
        let status_display = match status {
            "running" => status.green(),
            "completed" => status.cyan(),
            "failed" => status.red(),
            "cancelled" => status.yellow(),
            _ => status.normal(),
        };

        if long {
            println!("{}", format!("• {execution_id}").bold());
            let workflow_name = execution.workflow_name.as_deref().unwrap_or("unknown");
            println!(
                "  Workflow:     {} ({})",
                workflow_name, execution.workflow_id
            );
            println!("  Status:       {status_display}");
            if let Some(state) = execution.current_state.as_deref() {
                println!("  State:        {state}");
            }
            if execution.running_states.len() > 1 {
                println!("  Running:      {}", execution.running_states.join(", "));
            }
            if let Some(edge) = execution.edge_id {
                println!("  Edge host:    {edge}");
            }
            if let Some(started) = execution.started_at.as_deref() {
                println!("  Started:      {started}");
            }
            if let Some(updated) = execution.last_transition_at.as_deref() {
                println!("  Last updated: {updated}");
            }
            println!();
        } else {
            let workflow_name = execution.workflow_name.as_deref().unwrap_or("unknown");
            println!(
                "• {}  [{}]  {}",
                execution_id.to_string().green(),
                status_display,
                workflow_name
            );
        }
    }

    Ok(())
}

/// Describe a workflow (show YAML definition)
async fn describe_workflow(
    name: String,
    output_format: OutputFormat,
    host: &str,
    port: u16,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    let value = client
        .describe_workflow(&name)
        .await
        .context("Failed to get workflow details")?;

    match output_format {
        OutputFormat::Json | OutputFormat::Yaml => render_serialized(output_format, &value),
        OutputFormat::Text | OutputFormat::Table => {
            print!(
                "{}",
                serde_json::to_string_pretty(&value)
                    .context("Failed to serialize workflow details")?
            );
            Ok(())
        }
    }
}

/// Stream workflow execution logs
async fn stream_workflow_logs(
    execution_id: Uuid,
    follow: bool,
    transitions_only: bool,
    verbose: bool,
    errors_only: bool,
    host: &str,
    port: u16,
) -> Result<()> {
    println!("{}", "📡 Streaming workflow logs...".cyan());
    println!("   Execution ID: {execution_id}");
    if transitions_only {
        println!("   Filter:       State transitions only");
    }
    if errors_only {
        println!("   Filter:       Errors only");
    }
    if verbose {
        println!("   Mode:         Verbose");
    }
    println!();

    let client = crate::auth::api_client(host, port).await?;
    let options = crate::daemon::client::WorkflowLogOptions {
        transitions_only,
        errors_only,
        verbose,
    };

    if follow {
        client
            .stream_workflow_logs(execution_id, options)
            .await
            .context("Failed to stream logs")?;
    } else {
        let logs = client
            .get_workflow_logs(execution_id, options)
            .await
            .context("Failed to get logs")?;
        for event in logs.events {
            print!(
                "{}",
                crate::daemon::client::format_workflow_log_event(&event, verbose)
            );
        }
        if let Some(left_out) = logs.left_out {
            println!("{}", left_out.to_string().yellow());
        }
    }

    Ok(())
}

async fn get_workflow_execution(
    execution_id: Uuid,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    let execution = client
        .get_workflow_execution(execution_id)
        .await
        .context("Failed to get workflow execution")?;

    if output_format.is_structured() {
        return render_serialized(output_format, &execution);
    }

    println!("Workflow execution {execution_id}");
    println!(
        "  Workflow: {} ({})",
        execution.workflow_name.as_deref().unwrap_or("unknown"),
        execution.workflow_id
    );
    println!("  Status: {}", execution.status);
    if let Some(state) = execution.current_state.as_deref() {
        println!("  State: {state}");
    }
    if execution.running_states.len() > 1 {
        println!("  Running: {}", execution.running_states.join(", "));
    }
    if let Some(edge) = execution.edge_id {
        println!("  Edge host: {edge}");
    }
    if let Some(started_at) = execution.started_at.as_deref() {
        println!("  Started: {started_at}");
    }
    if let Some(updated_at) = execution.last_transition_at.as_deref() {
        println!("  Updated: {updated_at}");
    }
    if let Some(left_out) = &execution.left_out {
        println!("  {left_out}");
    }

    Ok(())
}

async fn signal_workflow_execution(
    execution_id: Uuid,
    response: String,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    client
        .signal_workflow_execution(execution_id, &response)
        .await
        .context("Failed to signal workflow execution")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowExecutionMutationOutput {
                execution_id,
                status: "signalled",
            },
        );
    }

    println!(
        "{}",
        format!("✓ Workflow execution {execution_id} signalled").green()
    );
    Ok(())
}

async fn cancel_workflow_execution(
    execution_id: Uuid,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    client
        .cancel_workflow_execution(execution_id)
        .await
        .context("Failed to cancel workflow execution")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowExecutionMutationOutput {
                execution_id,
                status: "cancelled",
            },
        );
    }

    println!(
        "{}",
        format!("✓ Workflow execution {execution_id} cancelled").green()
    );
    Ok(())
}

async fn remove_workflow_execution(
    execution_id: Uuid,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    client
        .remove_workflow_execution(execution_id)
        .await
        .context("Failed to remove workflow execution")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &WorkflowExecutionMutationOutput {
                execution_id,
                status: "removed",
            },
        );
    }

    println!(
        "{}",
        format!("✓ Workflow execution {execution_id} removed").green()
    );
    Ok(())
}

/// Archive or unarchive one version of a workflow (AEGIS ADR-148): nothing
/// is deleted.
async fn set_workflow_status(
    name: String,
    version: Option<String>,
    status: &str,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    let changed = client
        .set_status("workflows", &name, version.as_deref(), status)
        .await?;
    if output_format.is_structured() {
        return render_serialized(output_format, &changed);
    }
    let version = changed
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let verb = if status == "archived" {
        "archived"
    } else {
        "unarchived"
    };
    println!("{}", format!("✓ Workflow {name} {version} {verb}").green());
    Ok(())
}

/// Every version of a workflow, with its status and scope.
async fn workflow_versions(
    name: String,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;
    let rows = client.workflow_versions(&name).await?;
    if output_format.is_structured() {
        return render_serialized(output_format, &rows);
    }
    if rows.is_empty() {
        println!("{}", format!("No workflow named {name}").yellow());
        return Ok(());
    }
    println!("{:<12} {:<10} {:<8} ID", "VERSION", "STATUS", "SCOPE");
    for row in rows {
        let field = |key: &str| {
            row.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("-")
                .to_string()
        };
        println!(
            "{:<12} {:<10} {:<8} {}",
            field("version"),
            field("status"),
            field("scope"),
            field("id")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct WorkflowTestCli {
        #[command(subcommand)]
        command: WorkflowCommand,
    }

    /// Nothing is deleted (AEGIS ADR-148 A2, its Update of 2026-12-16): a
    /// workflow version is archived or unarchived, and its versions listed;
    /// `workflow delete` is gone, with no alias.
    #[test]
    fn a_workflow_is_archived_unarchived_and_listed_by_version_never_deleted() {
        for args in [
            vec!["workflow", "archive", "triage", "--version", "1.1.0"],
            vec!["workflow", "archive", "triage"],
            vec!["workflow", "unarchive", "triage", "--version", "1.1.0"],
            vec!["workflow", "versions", "triage"],
        ] {
            assert!(
                WorkflowTestCli::try_parse_from(&args).is_ok(),
                "{args:?} does not parse"
            );
        }
        assert!(
            WorkflowTestCli::try_parse_from(["workflow", "delete", "triage"]).is_err(),
            "workflow delete still parses"
        );
    }

    #[test]
    fn a_run_is_archived_brought_back_and_listed_among_the_archived() {
        let id = "00000000-0000-0000-0000-000000000007";
        for args in [
            vec!["workflow", "executions", "archive", id],
            vec!["workflow", "executions", "unarchive", id],
            vec!["workflow", "executions", "list", "--archived"],
        ] {
            assert!(
                WorkflowTestCli::try_parse_from(&args).is_ok(),
                "{args:?} does not parse"
            );
        }
        // The archived runs are listed for the whole workspace.
        let of_one = [
            "workflow",
            "executions",
            "list",
            "--archived",
            "--workflow",
            "triage",
        ];
        assert!(WorkflowTestCli::try_parse_from(of_one).is_err());
    }

    #[test]
    fn deploy_command_parses_force_flag() {
        let cli = WorkflowTestCli::try_parse_from(["workflow", "deploy", "./test.yaml", "--force"])
            .expect("deploy command should parse");

        match cli.command {
            WorkflowCommand::Deploy { file, force, .. } => {
                assert_eq!(file, PathBuf::from("./test.yaml"));
                assert!(force);
            }
            _ => panic!("expected deploy command"),
        }
    }

    #[tokio::test]
    async fn parse_json_or_yaml_input_supports_yaml_files() {
        let path =
            std::env::temp_dir().join(format!("aegis-workflow-input-{}.yaml", Uuid::new_v4()));
        tokio::fs::write(&path, "branch: main\nretries: 2\n")
            .await
            .unwrap();

        let parsed = parse_json_or_yaml_input(&format!("@{}", path.display()))
            .await
            .unwrap();
        assert_eq!(parsed["branch"], serde_json::json!("main"));
        assert_eq!(parsed["retries"], serde_json::json!(2));

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn parse_optional_object_input_rejects_scalar_values() {
        let err = parse_optional_object_input(Some("hello".to_string()), "workflow blackboard")
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("workflow blackboard must be a JSON/YAML object"));
    }
}
