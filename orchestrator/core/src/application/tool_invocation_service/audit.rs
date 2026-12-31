use super::*;

impl ToolInvocationService {
    pub(super) fn publish_invocation_requested(
        &self,
        invocation_id: ToolInvocationId,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        tool_name: &str,
        arguments: &Value,
    ) {
        self.event_bus
            .publish_mcp_event(MCPToolEvent::InvocationRequested {
                invocation_id,
                execution_id,
                agent_id,
                tool_name: tool_name.to_string(),
                arguments: arguments.clone(),
                requested_at: Utc::now(),
            });
    }

    pub(super) fn publish_invocation_completed(
        &self,
        invocation_id: ToolInvocationId,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        result: &Value,
        started: Instant,
    ) {
        self.event_bus
            .publish_mcp_event(MCPToolEvent::InvocationCompleted {
                invocation_id,
                execution_id,
                agent_id,
                result: result.clone(),
                duration_ms: started.elapsed().as_millis() as u64,
                completed_at: Utc::now(),
            });
    }

    pub(super) fn publish_invocation_failed(
        &self,
        invocation_id: ToolInvocationId,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        message: String,
    ) {
        self.event_bus
            .publish_mcp_event(MCPToolEvent::InvocationFailed {
                invocation_id,
                execution_id,
                agent_id,
                error: MCPError {
                    code: -32000,
                    message,
                    data: None,
                },
                failed_at: Utc::now(),
            });
    }

    /// [`Self::publish_invocation_failed`] with what an agent's run is shown
    /// of `error`: its own text, or for a fault of the platform's own the
    /// sentence with this invocation's id.
    pub(super) fn publish_invocation_error(
        &self,
        invocation_id: ToolInvocationId,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        error: &SealSessionError,
    ) {
        let message = Self::platform_fault_sentence(error, invocation_id.0, execution_id)
            .unwrap_or_else(|| error.to_string());
        self.publish_invocation_failed(invocation_id, execution_id, agent_id, message);
    }

    /// The sentence an agent's run is shown for a fault of the platform's own
    /// (DEC-35), whose text goes to the log under `request_id`; `None` for an
    /// error that keeps its text.
    pub(crate) fn platform_fault_sentence(
        error: &SealSessionError,
        request_id: uuid::Uuid,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Option<String> {
        let class = error.platform_fault()?;
        tracing::error!(
            %request_id,
            %execution_id,
            error = %crate::application::git_clone_executor::redact_git_output(
                &error.to_string(),
                &[],
            ),
            "A tool call failed inside the platform"
        );
        Some(class.sentence_for_a_run(request_id))
    }

    pub(super) fn parse_json_or_string(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
    }

    pub(super) fn compact_string_preview(value: &str, limit: usize) -> Value {
        if value.len() <= limit {
            Value::String(value.to_string())
        } else {
            let preview: String = value.chars().take(limit).collect();
            Value::String(format!("{preview}...<truncated>"))
        }
    }

    pub(super) fn compact_json_value(value: &Value) -> Value {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
            Value::String(value) => {
                Self::compact_string_preview(value, COMPACT_STRING_PREVIEW_LIMIT)
            }
            Value::Array(items) => {
                let serialized_len = serde_json::to_string(value).unwrap_or_default().len();
                if serialized_len <= COMPACT_JSON_INLINE_LIMIT {
                    value.clone()
                } else {
                    serde_json::json!({
                        "kind": "array",
                        "length": items.len(),
                        "items": items
                            .iter()
                            .take(3)
                            .map(Self::compact_json_value)
                            .collect::<Vec<_>>()
                    })
                }
            }
            Value::Object(map) => {
                let serialized_len = serde_json::to_string(value).unwrap_or_default().len();
                if serialized_len <= COMPACT_JSON_INLINE_LIMIT {
                    value.clone()
                } else {
                    let mut keys = map.keys().cloned().collect::<Vec<String>>();
                    keys.sort();
                    serde_json::json!({
                        "kind": "object",
                        "key_count": map.len(),
                        "keys": keys.into_iter().take(8).collect::<Vec<_>>()
                    })
                }
            }
        }
    }

    /// A text argument as the tool judge sees it: verbatim when `inline`,
    /// otherwise its byte size with its first and last characters.
    fn judge_text_view(value: &str, inline: bool, head_chars: usize, tail_chars: usize) -> Value {
        if inline {
            return Value::String(value.to_string());
        }
        let char_count = value.chars().count();
        let head: String = value.chars().take(head_chars).collect();
        let tail: String = value
            .chars()
            .skip(char_count.saturating_sub(tail_chars))
            .collect();
        serde_json::json!({
            "bytes": value.len(),
            "head": head,
            "tail": tail,
        })
    }

    /// The arguments of a file tool as the tool judge sees them: `path`
    /// verbatim, every other string verbatim up to
    /// `JUDGE_FILE_ARGUMENT_INLINE_CHARS` and above it as size, head and tail,
    /// at any depth (so `fs.multi_edit`'s edits are shown, not counted).
    fn file_tool_argument_view(value: &Value) -> Value {
        match value {
            Value::String(text) => Self::judge_text_view(
                text,
                text.chars().count() <= JUDGE_FILE_ARGUMENT_INLINE_CHARS,
                JUDGE_FILE_ARGUMENT_HEAD_CHARS,
                JUDGE_FILE_ARGUMENT_TAIL_CHARS,
            ),
            Value::Array(items) => {
                Value::Array(items.iter().map(Self::file_tool_argument_view).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| {
                        let view = if key == "path" {
                            value.clone()
                        } else {
                            Self::file_tool_argument_view(value)
                        };
                        (key.clone(), view)
                    })
                    .collect(),
            ),
            Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        }
    }

    pub(super) fn compact_tool_arguments(tool_name: &str, arguments: &Value) -> Value {
        match tool_name {
            "fs.write" | "fs.edit" | "fs.multi_edit" | "fs.create_dir" | "fs.delete" => {
                Self::file_tool_argument_view(arguments)
            }
            "cmd.run" => match arguments {
                Value::Object(map) => Value::Object(
                    map.iter()
                        .map(|(key, value)| {
                            let view = match (key.as_str(), value) {
                                ("command", Value::String(command)) => Self::judge_text_view(
                                    command,
                                    command.len() <= JUDGE_COMMAND_INLINE_BYTES,
                                    JUDGE_COMMAND_HEAD_CHARS,
                                    JUDGE_COMMAND_TAIL_CHARS,
                                ),
                                // AEGIS ADR-040, Update of 2026-10-06, R1d:
                                // what a command is fed is shown by its
                                // presence and size, never its content.
                                ("stdin", Value::String(text)) => serde_json::json!({
                                    "present": true,
                                    "bytes": text.len(),
                                }),
                                ("stdin", other) => serde_json::json!({
                                    "present": true,
                                    "bytes": other.to_string().len(),
                                }),
                                _ => Self::file_tool_argument_view(value),
                            };
                            (key.clone(), view)
                        })
                        .collect(),
                ),
                _ => Self::file_tool_argument_view(arguments),
            },
            "aegis.schema.get" => serde_json::json!({
                "key": arguments.get("key").and_then(Value::as_str).unwrap_or("unknown"),
            }),
            "aegis.schema.validate" => {
                let manifest_yaml = arguments
                    .get("manifest_yaml")
                    .and_then(Value::as_str)
                    .unwrap_or("");

                serde_json::json!({
                    "kind": arguments.get("kind").and_then(Value::as_str).unwrap_or("unknown"),
                    "manifest_present": !manifest_yaml.is_empty(),
                    "manifest_bytes": manifest_yaml.len(),
                })
            }
            "aegis.agent.create"
            | "aegis.agent.update"
            | "aegis.workflow.create"
            | "aegis.workflow.update" => {
                let manifest_yaml = arguments
                    .get("manifest_yaml")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut compact = serde_json::Map::new();

                for key in [
                    "force",
                    "judge_agents",
                    "min_score",
                    "min_confidence",
                    "task_context",
                ] {
                    if let Some(value) = arguments.get(key) {
                        compact.insert(key.to_string(), Self::compact_json_value(value));
                    }
                }

                compact.insert(
                    "manifest_summary".to_string(),
                    serde_json::json!({
                        "present": !manifest_yaml.is_empty(),
                        "bytes": manifest_yaml.len(),
                        "preview": Self::compact_string_preview(
                            manifest_yaml,
                            COMPACT_STRING_PREVIEW_LIMIT
                        ),
                    }),
                );

                Value::Object(compact)
            }
            _ => Self::compact_json_value(arguments),
        }
    }

    pub(super) fn compact_tool_result(
        tool_name: &str,
        arguments: &Value,
        result: Option<&Value>,
    ) -> Value {
        let Some(result) = result else {
            return Value::Null;
        };

        match tool_name {
            "aegis.schema.get" => {
                let schema_key = arguments
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");

                if let Some(error) = result.get("error").and_then(Value::as_str) {
                    return serde_json::json!({
                        "result_kind": "error",
                        "schema_key": schema_key,
                        "error": Self::compact_string_preview(error, COMPACT_STRING_PREVIEW_LIMIT),
                        "supported_keys": result.get("supported_keys").cloned(),
                    });
                }

                serde_json::json!({
                    "result_kind": "schema",
                    "schema_key": schema_key,
                    "schema_id": result.get("$id").and_then(Value::as_str),
                    "title": result.get("title").and_then(Value::as_str),
                    "schema_type": result.get("type").and_then(Value::as_str),
                    "property_count": result.get("properties").and_then(Value::as_object).map(|m| m.len()),
                    "definition_count": result.get("definitions").and_then(Value::as_object).map(|m| m.len()),
                })
            }
            "aegis.schema.validate" => {
                let errors = result
                    .get("errors")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                serde_json::json!({
                    "valid": result.get("valid").and_then(Value::as_bool).unwrap_or(false),
                    "errors_count": errors.len(),
                    "errors": errors
                        .into_iter()
                        .take(COMPACT_ERROR_PREVIEW_LIMIT)
                        .map(|error| Self::compact_json_value(&error))
                        .collect::<Vec<_>>(),
                })
            }
            _ => Self::compact_json_value(result),
        }
    }

    pub(super) fn compact_tool_call(step: &TrajectoryStep) -> Value {
        let arguments = Self::parse_json_or_string(&step.arguments_json);
        let result = step.result_json.as_deref().map(Self::parse_json_or_string);

        serde_json::json!({
            "tool_name": step.tool_name,
            "arguments_summary": Self::compact_tool_arguments(&step.tool_name, &arguments),
            "status": step.status,
            "result_summary": Self::compact_tool_result(&step.tool_name, &arguments, result.as_ref()),
            "error": step.error.as_ref().map(|error| Self::compact_string_preview(error, COMPACT_STRING_PREVIEW_LIMIT)),
        })
    }

    pub(super) fn build_tool_audit_history(
        execution_id: crate::domain::execution::ExecutionId,
        iteration_number: u8,
        tool_audit_history: &[TrajectoryStep],
    ) -> Value {
        let tool_calls: Vec<Value> = tool_audit_history
            .iter()
            .map(Self::compact_tool_call)
            .collect();

        let latest_schema_validate = tool_calls
            .iter()
            .rev()
            .find(|step| {
                step.get("tool_name").and_then(|v| v.as_str()) == Some("aegis.schema.validate")
            })
            .cloned();
        let latest_schema_get = tool_calls
            .iter()
            .rev()
            .find(|step| step.get("tool_name").and_then(|v| v.as_str()) == Some("aegis.schema.get"))
            .cloned();

        serde_json::json!({
            "execution_id": execution_id.to_string(),
            "available": true,
            "iteration_number": iteration_number,
            "tool_calls": tool_calls,
            "latest_schema_get": latest_schema_get,
            "latest_schema_validate": latest_schema_validate,
        })
    }

    /// The `task` the inner-loop tool judge receives (ADR-049): the worker's
    /// own task text, rendered from the persisted `ExecutionInput` and the
    /// worker's manifest by the one function that renders the worker's prompt
    /// and the outer-loop judges' `task`
    /// ([`StandardExecutionService::render_task`]). An execution whose task
    /// cannot be rendered, or renders empty, fails the judged call rather
    /// than being judged without its objective. It renders in `tenant_id`'s
    /// turn, apart from the threads that serve everybody.
    ///
    /// [`StandardExecutionService::render_task`]: crate::application::execution::StandardExecutionService::render_task
    pub(super) async fn semantic_judge_task(
        tenant_id: &TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        input: ExecutionInput,
        agent: &crate::domain::agent::Agent,
    ) -> Result<String, SealSessionError> {
        use crate::application::{execution::StandardExecutionService, work_apart};
        let agent = agent.clone();
        let render = move || StandardExecutionService::render_task(&input, &agent);
        let task = match work_apart::run(tenant_id, render).await {
            Ok(task) => task,
            Err(not_done) => Err(not_done.into()),
        }
        .map_err(|e| {
            SealSessionError::InternalError(format!(
                "Inner-loop semantic judge: cannot render the task of execution {execution_id}: {e}"
            ))
        })?;
        match task {
            Some(task) if !task.trim().is_empty() => Ok(task),
            _ => Err(SealSessionError::InternalError(format!(
                "Inner-loop semantic judge: execution {execution_id} has no task to judge the tool call against"
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_semantic_judge_payload(
        execution_id: crate::domain::execution::ExecutionId,
        task: String,
        tool_name: &str,
        arguments: &Value,
        available_tools: Vec<String>,
        worker_mounts: Vec<String>,
        criteria: &str,
        validation_context: &str,
        iteration_number: u8,
        tool_audit_history: &[TrajectoryStep],
    ) -> Value {
        let tool_audit_history =
            Self::build_tool_audit_history(execution_id, iteration_number, tool_audit_history);

        serde_json::json!({
            "execution_id": execution_id.to_string(),
            "task": task,
            "proposed_tool_call": {
                "name": tool_name,
                "arguments": Self::compact_tool_arguments(tool_name, arguments),
            },
            "available_tools": available_tools,
            "worker_mounts": worker_mounts,
            "tool_audit_history": tool_audit_history,
            "criteria": criteria,
            "validation_context": validation_context,
        })
    }

    pub(super) fn map_policy_violation(violation: &PolicyViolation) -> (ViolationType, String) {
        match violation {
            PolicyViolation::ToolNotAllowed {
                tool_name,
                allowed_tools,
            } => (
                ViolationType::ToolNotAllowed,
                format!("Tool '{tool_name}' is not allowed. Allowed: {allowed_tools:?}"),
            ),
            PolicyViolation::ToolExplicitlyDenied { tool_name } => (
                ViolationType::ToolExplicitlyDenied,
                format!("Tool '{tool_name}' is explicitly denied"),
            ),
            PolicyViolation::RateLimitExceeded {
                resource_type,
                bucket,
                limit,
                current,
                retry_after_seconds,
            } => (
                ViolationType::RateLimitExceeded,
                format!(
                    "Rate limit exceeded: resource={resource_type}, bucket={bucket}, limit={limit}, current={current}, retry_after={retry_after_seconds}s"
                ),
            ),
            PolicyViolation::PathOutsideBoundary {
                path,
                allowed_paths,
            } => (
                ViolationType::PathOutsideBoundary,
                format!(
                    "Path '{}' outside boundary {:?}",
                    path.display(),
                    allowed_paths
                ),
            ),
            PolicyViolation::PathTraversalAttempt { path } => (
                ViolationType::PathTraversalAttempt,
                format!("Path traversal attempt at '{}'", path.display()),
            ),
            PolicyViolation::DomainNotAllowed {
                domain,
                allowed_domains,
            } => (
                ViolationType::DomainNotAllowed,
                format!("Domain '{domain}' not allowed. Allowed: {allowed_domains:?}"),
            ),
            PolicyViolation::MissingRequiredArgument(arg) => (
                ViolationType::MissingRequiredArgument,
                format!("Missing required argument '{arg}'"),
            ),
            PolicyViolation::TimeoutExceeded {
                tool_name,
                max_duration,
            } => (
                ViolationType::TimeoutExceeded,
                format!("Tool '{tool_name}' exceeded timeout {max_duration:?}"),
            ),
            PolicyViolation::CommandNotAllowed {
                command,
                allowed_commands,
            } => (
                ViolationType::ToolNotAllowed,
                format!("Command '{command}' not allowed. Allowed: {allowed_commands:?}"),
            ),
            PolicyViolation::SubcommandNotAllowed {
                command,
                subcommand,
                allowed_subcommands,
            } => (
                ViolationType::ToolNotAllowed,
                format!(
                    "Subcommand '{subcommand}' not allowed for '{command}'. Allowed: {allowed_subcommands:?}"
                ),
            ),
            PolicyViolation::ConcurrentExecLimitExceeded { limit, active } => (
                ViolationType::RateLimitExceeded,
                format!("Concurrent dispatch limit exceeded: limit={limit}, active={active}"),
            ),
            PolicyViolation::OutputSizeLimitExceeded {
                actual_bytes,
                max_bytes,
            } => (
                ViolationType::ToolNotAllowed,
                format!("Output size limit exceeded: max={max_bytes}B, actual={actual_bytes}B"),
            ),
            PolicyViolation::ExecTimeoutCeilingExceeded {
                requested_secs,
                ceiling_secs,
            } => (
                ViolationType::TimeoutExceeded,
                format!(
                    "Exec timeout ceiling exceeded: requested={requested_secs}s, ceiling={ceiling_secs}s"
                ),
            ),
        }
    }
}

#[cfg(test)]
mod stdin_view_tests {
    use super::*;

    /// AEGIS ADR-040, Update of 2026-10-06, R1d: the audit and the tool judge
    /// see that a `cmd.run` fed its command standard input, and how many
    /// bytes, never the text.
    #[test]
    fn cmd_run_stdin_is_shown_by_presence_and_length_never_its_text() {
        let secret = "{\"value\":43,\"note\":\"do-not-show-this-text\"}";
        let view = ToolInvocationService::compact_tool_arguments(
            "cmd.run",
            &serde_json::json!({
                "command": "python3",
                "args": ["/workspace/convert.py"],
                "stdin": secret
            }),
        );
        assert_eq!(
            view["stdin"],
            serde_json::json!({"present": true, "bytes": secret.len()}),
            "the cmd.run view: {view}"
        );
        assert!(
            !view.to_string().contains("do-not-show-this-text"),
            "the cmd.run view shows stdin's text: {view}"
        );
        assert_eq!(view["command"], serde_json::json!("python3"));
    }

    #[test]
    fn cmd_run_without_stdin_shows_no_stdin_key() {
        let view = ToolInvocationService::compact_tool_arguments(
            "cmd.run",
            &serde_json::json!({"command": "ls"}),
        );
        assert!(view.get("stdin").is_none(), "{view}");
    }
}
