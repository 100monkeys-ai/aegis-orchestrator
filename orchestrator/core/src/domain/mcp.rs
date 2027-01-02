// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # MCP Domain Types (BC-4 Tools, ADR-033/035)
//!
//! Domain types for the MCP (Model Context Protocol) Tool Integration bounded
//! context. The orchestrator acts as an **Orchestrator Proxy** — all agent tool
//! calls are routed through it; agents never access tool servers or external
//! APIs directly (see ADR-033 §1).
//!
//! ## Key Types
//!
//! | Type | Role |
//! |------|------|
//! | [`ToolInvocationId`] | Identifies a single tool call within an execution |
//! | [`ToolPolicy`] | Security constraints on tool usage (paths, domains, rate limits) |
//! | [`PolicyViolation`] | Describes why a tool call was rejected by `SecurityContext` |
//! | [`MCPError`] | JSON-RPC error value object returned to agents on failure |
//! | [`CredentialRef`] | Opaque reference to a credential in the secret store |
//!
//! ## Credential Isolation
//!
//! [`CredentialRef`] stores a *reference* (path/key) to the credential, not
//! the credential itself. Credentials are resolved by the orchestrator's
//! `SecretsManager` (ADR-034); they are never written to agent container
//! memory.
//!
//! The orchestrator runs no MCP server of its own: an external tool comes
//! through the SEAL gateway (AEGIS ADR-132, Update G1 and G4).
//!
//! See ADR-033 (Orchestrator-Mediated MCP Tool Routing), ADR-035 (SEAL),
//! AGENTS.md §Tools & Integration Domain.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

/// Unique identifier for a single MCP tool invocation.
///
/// Spans the lifetime of one `tool/invoke` JSON-RPC call. Used in
/// `MCPToolEvent::InvocationRequested` / `InvocationCompleted` pairs for
/// end-to-end correlation in audit logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolInvocationId(pub Uuid);

impl ToolInvocationId {
    /// Generate a new random `ToolInvocationId`.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ToolInvocationId {
    fn default() -> Self {
        Self::new()
    }
}

/// Opaque reference to a credential in the orchestrator's secret store.
///
/// Stores a *key path* only — never the credential value itself.
/// The orchestrator resolves this reference via `SecretsManager` (ADR-034),
/// ensuring credentials are never written to agent container memory
/// (Credential Isolation, ADR-033).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRef {
    /// Which backend holds the credential.
    pub store_type: CredentialStoreType,
    /// Key or path within that backend (e.g. `"env:GMAIL_TOKEN"` or `"secret:tenant/kv/gmail"`).
    pub key: String,
}

/// Credential storage backend discriminant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialStoreType {
    /// Read from the orchestrator process's environment variables.
    /// Suitable for development; not recommended for production.
    Environment,
    /// Read from the orchestrator-managed secret store ACL (ADR-034).
    SecretStore,
}

impl CredentialRef {
    pub fn from_env(key: &str) -> Self {
        Self {
            store_type: CredentialStoreType::Environment,
            key: key.to_string(),
        }
    }

    pub fn from_secret_store(path: &str) -> Self {
        Self {
            store_type: CredentialStoreType::SecretStore,
            key: format!("secret:{path}"),
        }
    }
}

/// JSON-RPC error value returned to agents when a tool invocation fails.
///
/// Follows the JSON-RPC 2.0 error object schema. The `code` field uses
/// MCP-standard codes (e.g. `-32603` for internal error).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MCPError {
    /// JSON-RPC error code.
    pub code: i32,
    /// Human-readable error message (never contains credentials).
    pub message: String,
    /// Optional structured context data for debugging.
    pub data: Option<Value>,
}

/// Re-export from the canonical owner (BC-4 Security Context).
/// Kept here so that existing `use crate::domain::mcp::PolicyViolation` paths
/// continue to compile. New code should import from
/// `crate::domain::security_context::PolicyViolation` instead.
pub use crate::domain::security_context::PolicyViolation;

fn extract_domain(url: &str) -> String {
    if let Ok(url) = url::Url::parse(url) {
        url.host_str().unwrap_or("").to_string()
    } else {
        "".to_string()
    }
}

/// Defines agent-specific constraints on tool usage, enforced before invocation reaches MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolPolicy {
    // Allowlists
    pub allowed_tools: Vec<String>,
    pub denied_tools: Vec<String>,

    // Path constraints (for filesystem tools)
    pub allowed_paths: Vec<PathBuf>,
    pub deny_path_traversal: bool,

    // Network constraints (for external tools)
    pub allowed_domains: Vec<String>,

    // Rate limiting
    pub max_calls_per_execution: u32,
    pub max_calls_per_tool: HashMap<String, u32>,
    pub timeout_per_call: Duration,
}

impl ToolPolicy {
    pub fn is_tool_allowed(&self, tool_name: &str) -> bool {
        self.allowed_tools.iter().any(|allowed| {
            if allowed.ends_with(".*") {
                let prefix = allowed.trim_end_matches(".*");
                tool_name.starts_with(prefix)
            } else {
                allowed == tool_name
            }
        })
    }

    pub fn is_tool_denied(&self, tool_name: &str) -> bool {
        self.denied_tools.iter().any(|denied| {
            if denied.ends_with(".*") {
                let prefix = denied.trim_end_matches(".*");
                tool_name.starts_with(prefix)
            } else {
                denied == tool_name
            }
        })
    }

    pub fn validate_invocation(
        &self,
        tool_name: &str,
        arguments: &Value,
        current_call_count: u32,
    ) -> Result<(), PolicyViolation> {
        // 1. Check allowlist
        if !self.is_tool_allowed(tool_name) {
            return Err(PolicyViolation::ToolNotAllowed {
                tool_name: tool_name.to_string(),
                allowed_tools: self.allowed_tools.clone(),
            });
        }

        // 2. Check denylist (explicit denials override allowlist)
        if self.is_tool_denied(tool_name) {
            return Err(PolicyViolation::ToolExplicitlyDenied {
                tool_name: tool_name.to_string(),
            });
        }

        // 3. Rate limit check
        if current_call_count >= self.max_calls_per_execution {
            return Err(PolicyViolation::RateLimitExceeded {
                resource_type: "SealToolCall".to_string(),
                bucket: "per_execution".to_string(),
                limit: self.max_calls_per_execution as u64,
                current: current_call_count as u64,
                retry_after_seconds: 0,
            });
        }

        // 4. Tool-specific validation
        if tool_name.starts_with("filesystem.") {
            self.validate_filesystem_access(arguments)?;
        }

        if tool_name.starts_with("web-search.") {
            self.validate_network_access(arguments)?;
        }

        Ok(())
    }

    fn validate_filesystem_access(&self, arguments: &Value) -> Result<(), PolicyViolation> {
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .ok_or(PolicyViolation::MissingRequiredArgument("path".to_string()))?;

        let path = PathBuf::from(path);

        // Check path traversal attempts
        if self.deny_path_traversal && path.to_str().unwrap_or("").contains("..") {
            return Err(PolicyViolation::PathTraversalAttempt { path });
        }

        // Check against allowed volume boundaries
        if !self
            .allowed_paths
            .iter()
            .any(|allowed| path.starts_with(allowed))
        {
            return Err(PolicyViolation::PathOutsideBoundary {
                path,
                allowed_paths: self.allowed_paths.clone(),
            });
        }

        Ok(())
    }

    fn validate_network_access(&self, arguments: &Value) -> Result<(), PolicyViolation> {
        // Extract domain from arguments (tool-specific logic)
        if let Some(url) = arguments.get("url").and_then(Value::as_str) {
            let domain = extract_domain(url);
            if !self.allowed_domains.iter().any(|d| domain.ends_with(d)) {
                return Err(PolicyViolation::DomainNotAllowed {
                    domain,
                    allowed_domains: self.allowed_domains.clone(),
                });
            }
        }

        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tool Input Contract (BC-4/BC-12, ADR-055)
// ─────────────────────────────────────────────────────────────────────────────

/// Domain value object encoding the **required-argument contract** for every
/// known built-in and management tool exposed via the SEAL tool path (ADR-055).
///
/// # Why this lives in the domain layer
///
/// Which parameters a tool *requires* is a fact about the tool's interface —
/// it is domain knowledge, not orchestration logic.  Placing it here keeps the
/// Application Layer (`ToolInvocationService`) free of per-tool business rules
/// and makes the contracts discoverable, testable, and evolvable independently
/// of routing or execution plumbing.
///
/// # Usage
///
/// ```rust,ignore
/// ToolInputContract::validate("aegis.agent.create", &args)
///     .map_err(|msg| SealSessionError::InvalidArguments(msg))?;
/// ```
pub struct ToolInputContract;

/// The built-in tools whose stored call carries the version of what it
/// changes, and the argument holding it (AEGIS ADR-151 P1): the ETag a
/// calendar write's admission read, and the saved version a state apply's
/// admission read. The gate stores it as the held call's precondition.
const VERSION_ARGUMENTS: &[(&str, &str)] = &[
    ("calendar.update", "etag"),
    ("calendar.delete", "etag"),
    ("calendar.respond", "etag"),
    ("aegis.host_state.apply", "version"),
    ("aegis.provider_state.apply", "version"),
];

/// One tool's declaration to the approval gate, part of its input contract
/// (AEGIS ADR-126, Update of 2026-10-04, clause 1).
pub struct ApprovalDeclaration {
    pub tool: &'static str,
    pub binding_argument: Option<&'static str>,
    pub approval_summary: Option<&'static [&'static str]>,
}

/// The built-in tools' declarations to the approval gate: `mail.send` and
/// `mail.reply` act through the mailbox their `mailbox` argument names, and
/// a person reads the mailbox, the recipients, the subject and the body
/// before answering (AEGIS ADR-125's Update of 2026-10-07 clause 3 and its
/// Update of 2026-10-07 (3) clause 12). `mail.delete` acts through the same
/// argument and shows the mailbox, the thread, and the thread's subject and
/// senders, which its admission reads before the gate (its Update of
/// 2026-10-08 (4) clause 20); `mail.archive` declares the same (its Update
/// of 2026-10-08 (5) clause 29). `mail.forward` acts through `mailbox` and
/// shows the recipients, the subject, the note, each forwarded message's
/// sender, subject and date, and the files, which its admission reads
/// before the gate (its Update of 2026-10-08 (5) clause 35). The four calendar writes act through the
/// calendar account their `account` argument names, and a person reads the
/// event, its time and its attendees before answering; for update, delete
/// and respond the admission reads those values from the event before the
/// gate (AEGIS ADR-138 K7, K7a). A gateway or MCP tool declares the same
/// keys on its capability entry in the node configuration.
pub const APPROVAL_DECLARATIONS: &[ApprovalDeclaration] = &[
    // A spoke's registration says first what a yes does (`what_happens`,
    // written by the server before the gate), then shows the whole spoke.
    ApprovalDeclaration {
        tool: "aegis.edge.spoke.register",
        binding_argument: None,
        approval_summary: Some(&[
            "what_happens",
            "name",
            "hub",
            "address",
            "port",
            "user",
            "ssh_key",
            "host_key",
            "daemon",
            "tags",
            "labels",
        ]),
    },
    // A secret's write shows its value's length and the code of its encrypted
    // form, never the value, which the stored call does not carry.
    // AEGIS ADR-151: a push shows the commits it sends, and a merge the pull
    // request it merges, each as core read it before the gate.
    ApprovalDeclaration {
        tool: "aegis.git.push",
        binding_argument: None,
        approval_summary: Some(&[
            "repository",
            "remote_url",
            "remote",
            "branch",
            "commits",
            "head",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.git.land",
        binding_argument: None,
        approval_summary: Some(&[
            "repository",
            "remote_url",
            "branch",
            "into",
            "commits",
            "head",
        ]),
    },
    ApprovalDeclaration {
        tool: "github.merge_pull_request",
        binding_argument: None,
        approval_summary: Some(&[
            "owner",
            "repo",
            "pullNumber",
            "title",
            "from",
            "into",
            "merges",
            "url",
            "merge_method",
            "commit_title",
            "commit_message",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.secret.write",
        binding_argument: None,
        approval_summary: Some(&["store", "path", "field", "length", "sealed_sha256"]),
    },
    // ITEM-370: a workflow's landing shows the lane it lands, and its
    // archive push what is sent and where, as Carbon Forge answers them.
    ApprovalDeclaration {
        tool: "aegis.tree.land",
        binding_argument: None,
        approval_summary: Some(&[
            "tree",
            "lane",
            "made_by",
            "intent",
            "patches",
            "files",
            "composition_hash",
            "drift",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.archive.push",
        binding_argument: None,
        approval_summary: Some(&[
            "tree",
            "cut",
            "cut_made",
            "made_by",
            "commit",
            "remote",
            "remote_has",
            "sends",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.secret.delete",
        binding_argument: None,
        approval_summary: Some(&["store", "path", "field"]),
    },
    // AEGIS ADR-164 W2: a workload identity change shows the whole record,
    // as it is put and as it stands (`current`).
    ApprovalDeclaration {
        tool: "aegis.identity.issuer.put",
        binding_argument: None,
        approval_summary: Some(&[
            "issuer",
            "name",
            "kind",
            "jwks_url",
            "audience",
            "algorithms",
            "max_token_lifetime_seconds",
            "run_url_template",
            "status",
            "current",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.identity.issuer.delete",
        binding_argument: None,
        approval_summary: Some(&["issuer", "current"]),
    },
    ApprovalDeclaration {
        tool: "aegis.identity.binding.put",
        binding_argument: None,
        approval_summary: Some(&[
            "issuer",
            "name",
            "claim_matches",
            "allow_pull_request_refs",
            "profile",
            "security_context",
            "vault_paths",
            "token_ttl_seconds",
            "status",
            "current",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.identity.binding.delete",
        binding_argument: None,
        approval_summary: Some(&["issuer", "name", "current"]),
    },
    // AEGIS ADR-174 D6, Update of 2026-12-22: a publish binding change
    // shows the whole binding, as it is put and as it stands (`current`).
    // It names the vault path of the push credential, never a value.
    ApprovalDeclaration {
        tool: "aegis.publish.binding.put",
        binding_argument: None,
        approval_summary: Some(&[
            "name",
            "instance_id",
            "workspace_id",
            "tree_id",
            "registry",
            "images",
            "destination_prefix",
            "vault_path",
            "status",
            "current",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.publish.binding.delete",
        binding_argument: None,
        approval_summary: Some(&["name", "current"]),
    },
    // Carbon Forge ADR-0217 D3.9: an environment change shows the whole
    // environment, as it is put and as it stands (`current`).
    ApprovalDeclaration {
        tool: "aegis.environment.put",
        binding_argument: None,
        approval_summary: Some(&[
            "name",
            "reviewers",
            "prevent_self_review",
            "wait_minutes",
            "deploys_from",
            "secret_paths",
            "status",
            "current",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.environment.delete",
        binding_argument: None,
        approval_summary: Some(&["name", "current"]),
    },
    // What an apply runs is the saved state, so its card shows the version
    // and the manifest it stands on, read before the gate (AEGIS ADR-151). A
    // run's step that sets `vars` shows those: its apply makes the version.
    // One that names its tree's file shows that file's full text, the files
    // named in it and what differs on the hosts (AEGIS ADR-157).
    ApprovalDeclaration {
        tool: "aegis.host_state.apply",
        binding_argument: None,
        approval_summary: Some(&[
            "name",
            "version",
            "path",
            "vars",
            "hosts",
            "host_vars",
            "secrets",
            "plan",
            "files",
            "manifest_yaml",
        ]),
    },
    // A fleet call and a daemon release show the hosts they reach, read before
    // the gate: a yes is for those and no other (AEGIS ADR-117). A workflow's
    // step names its tool `tool`, and its release by `url` and `sha256`.
    ApprovalDeclaration {
        tool: "aegis.edge.fleet.invoke",
        binding_argument: None,
        approval_summary: Some(&[
            "asked_from",
            "tool_name",
            "tool",
            "args",
            "hosts",
            "hosts_that_may_refuse",
            "target",
            "security_context",
            "mode",
            "batch",
            "max_concurrency",
            "failure_policy",
            "stop_after",
            "require_min_targets",
            "deadline_secs",
        ]),
    },
    ApprovalDeclaration {
        tool: "aegis.edge.daemon.release",
        binding_argument: None,
        approval_summary: Some(&["asked_from", "release", "url", "sha256", "hosts", "target"]),
    },
    ApprovalDeclaration {
        tool: "aegis.provider_state.apply",
        // The App's connection the apply names, where its provider takes one;
        // `app` shows it. A standing choice made for it covers no other.
        binding_argument: Some("connection"),
        approval_summary: Some(&[
            "name",
            "version",
            "provider",
            "server",
            "address",
            "tools",
            "fixed_arguments",
            "credential",
            "connection",
            "app",
            "not_covered",
            "plan",
            "manifest_yaml",
        ]),
    },
    ApprovalDeclaration {
        tool: "mail.send",
        binding_argument: Some("mailbox"),
        approval_summary: Some(&["mailbox", "to", "cc", "subject", "body", "attachment_names"]),
    },
    ApprovalDeclaration {
        tool: "mail.reply",
        binding_argument: Some("mailbox"),
        approval_summary: Some(&["mailbox", "to", "cc", "subject", "body", "attachment_names"]),
    },
    ApprovalDeclaration {
        tool: "mail.delete",
        binding_argument: Some("mailbox"),
        approval_summary: Some(&["mailbox", "thread_id", "subject", "from"]),
    },
    ApprovalDeclaration {
        tool: "mail.archive",
        binding_argument: Some("mailbox"),
        approval_summary: Some(&["mailbox", "thread_id", "subject", "from"]),
    },
    ApprovalDeclaration {
        tool: "mail.forward",
        binding_argument: Some("mailbox"),
        approval_summary: Some(&[
            "mailbox",
            "to",
            "cc",
            "subject",
            "note",
            "forwarded",
            "attachment_names",
        ]),
    },
    ApprovalDeclaration {
        tool: "calendar.create",
        binding_argument: Some("account"),
        approval_summary: Some(&[
            "account",
            "calendar_id",
            "title",
            "start",
            "end",
            "attendees",
            "location",
            "description",
        ]),
    },
    ApprovalDeclaration {
        tool: "calendar.update",
        binding_argument: Some("account"),
        approval_summary: Some(&[
            "account",
            "event_id",
            "current_title",
            "current_start",
            "will_be_emptied",
            "title",
            "start",
            "end",
            "attendees",
            "location",
            "description",
        ]),
    },
    ApprovalDeclaration {
        tool: "calendar.delete",
        binding_argument: Some("account"),
        approval_summary: Some(&["account", "event_id", "title", "start", "end", "attendees"]),
    },
    ApprovalDeclaration {
        tool: "calendar.respond",
        binding_argument: Some("account"),
        approval_summary: Some(&[
            "account",
            "event_id",
            "title",
            "start",
            "organizer",
            "repeats",
            "response",
        ]),
    },
];

impl ToolInputContract {
    /// Returns the required parameter names for `tool_name`, or an empty slice
    /// for tools with no required parameters or unknown tool names.
    ///
    /// Unknown names return `&[]` — the call is passed through; the router
    /// will reject truly unrecognised tools with an appropriate routing error.
    pub fn required_fields(tool_name: &str) -> &'static [&'static str] {
        match tool_name {
            "aegis.execute" => &["prompt"],
            "aegis.agent.create" | "aegis.agent.update" => &["manifest_yaml"],
            "aegis.agent.export" => &["name"],
            "aegis.task.execute" | "aegis.agent.logs" => &["agent_id"],
            "aegis.agent.generate" | "aegis.workflow.generate" => &["input"],
            "aegis.workflow.validate" => &["manifest_yaml"],
            "aegis.workflow.create" | "aegis.workflow.update" => &["manifest_yaml"],
            "aegis.workflow.export" | "aegis.workflow.run" => &["name"],
            "aegis.agent.archive"
            | "aegis.agent.unarchive"
            | "aegis.agent.versions"
            | "aegis.workflow.archive"
            | "aegis.workflow.unarchive"
            | "aegis.workflow.versions" => &["name"],
            "aegis.workflow.logs"
            | "aegis.workflow.status"
            | "aegis.workflow.executions.get"
            | "aegis.workflow.executions.archive"
            | "aegis.workflow.executions.unarchive"
            | "aegis.task.archive"
            | "aegis.task.unarchive"
            | "aegis.workflow.cancel"
            | "aegis.workflow.remove" => &["execution_id"],
            "aegis.workflow.signal" => &["execution_id", "response"],
            "aegis.task.status" | "aegis.task.wait" | "aegis.task.logs" | "aegis.task.cancel"
            | "aegis.task.remove" => &["execution_id"],
            "aegis.goal.cancel" => &["goal_id"],
            "aegis.schedule.create" => &["name", "target_kind", "target"],
            "aegis.host_state.create" | "aegis.host_state.validate" => &["manifest_yaml"],
            "aegis.host_state.update" => &["name", "manifest_yaml"],
            "aegis.host_state.get"
            | "aegis.host_state.plan"
            | "aegis.host_state.apply"
            | "aegis.host_state.archive" => &["name"],
            "aegis.provider_state.create" | "aegis.provider_state.validate" => &["manifest_yaml"],
            "aegis.provider_state.update" => &["name", "manifest_yaml"],
            "aegis.provider_state.get"
            | "aegis.provider_state.plan"
            | "aegis.provider_state.apply"
            | "aegis.provider_state.archive"
            | "aegis.provider_state.provider.get"
            | "aegis.provider_state.provider.delete" => &["name"],
            "aegis.provider_state.provider.put" => &["registration"],
            "aegis.edge.spoke.register" => {
                &["name", "hub", "address", "user", "host_key", "ssh_key"]
            }
            "aegis.edge.ring.delete" => &["ring_id"],
            "aegis.edge.enrollment.issue" => &["issued_to"],
            "aegis.edge.host.update" | "aegis.edge.host.revoke" => &["node_id"],
            "aegis.edge.group.create" => &["name", "selector"],
            "aegis.edge.group.update" | "aegis.edge.group.delete" => &["group_id"],
            "aegis.edge.spoke.get" | "aegis.edge.spoke.delete" => &["spoke_id"],
            "aegis.edge.spoke.bootstrap" => &["spoke_id", "release"],
            "aegis.edge.daemon.release" => &["target", "release"],
            "aegis.edge.facts" => &["target", "groups"],
            // The value is taken out of a write before this check.
            "aegis.secret.write" => &["store", "path", "field"],
            "aegis.secret.list" => &["store"],
            "aegis.secret.delete" => &["store", "path"],
            "aegis.identity.issuer.put" => &[
                "issuer",
                "name",
                "jwks_url",
                "kind",
                "audience",
                "algorithms",
            ],
            "aegis.identity.issuer.delete" => &["issuer"],
            "aegis.identity.binding.put" => &[
                "issuer",
                "name",
                "claim_matches",
                "profile",
                "security_context",
            ],
            "aegis.identity.binding.delete" => &["issuer", "name"],
            "aegis.publish.binding.put" => &[
                "name",
                "instance_id",
                "workspace_id",
                "tree_id",
                "registry",
                "vault_path",
            ],
            "aegis.publish.binding.delete" => &["name"],
            "aegis.environment.put" => &["name", "deploys_from"],
            "aegis.environment.delete" => &["name"],
            "aegis.schedule.get"
            | "aegis.schedule.update"
            | "aegis.schedule.pause"
            | "aegis.schedule.resume"
            | "aegis.schedule.run_now"
            | "aegis.schedule.delete"
            | "aegis.schedule.runs" => &["schedule_id"],
            "aegis.document.render" => &["content", "format"],
            "aegis.schema.get" => &["key"],
            "aegis.schema.validate" => &["kind", "manifest_yaml"],
            "cmd.run" => &["command"],
            "fs.read" | "fs.list" | "fs.create_dir" | "fs.delete" => &["path"],
            "fs.write" => &["path", "content"],
            "fs.edit" => &["path", "target_content", "replacement_content"],
            "fs.multi_edit" => &["path", "edits"],
            "fs.grep" | "fs.glob" => &["pattern", "path"],
            "fs.search" => &["needle"],
            "web.search" => &["query"],
            "web.fetch" => &["url"],
            "mail.list" => &[],
            "mail.read" | "mail.label" | "mail.delete" | "mail.archive" => &["thread_id"],
            "mail.draft" => &["body"],
            "mail.send" => &["to", "subject", "body"],
            "mail.reply" => &["thread_id", "to", "subject", "body"],
            "mail.attachment" => &["uid", "part"],
            "aegis.image.generate" => &["prompt"],
            "mail.forward" => &["thread_id", "to"],
            "calendar.calendars" => &[],
            "calendar.list" => &["calendar_id"],
            "calendar.read" | "calendar.update" | "calendar.delete" => &["calendar_id", "event_id"],
            "calendar.create" => &["calendar_id", "title", "start", "end"],
            "calendar.respond" => &["calendar_id", "event_id", "response"],
            "aegis.tools.list" | "aegis.tools.search" | "aegis.git.list" => &[],
            _ => &[],
        }
    }

    /// What `tool_name`'s input contract declares to the approval gate: the
    /// argument naming the binding the call acts through, and the arguments
    /// its summary lists (AEGIS ADR-126, Update of 2026-10-04, clause 1).
    /// A tool declares them in [`APPROVAL_DECLARATIONS`]; an undeclared tool
    /// gets the empty contract (the gate's fallback).
    pub fn approval_contract(tool_name: &str) -> crate::domain::tool_approval::ApprovalContract {
        APPROVAL_DECLARATIONS
            .iter()
            .find(|d| d.tool == tool_name)
            .map(|d| crate::domain::tool_approval::ApprovalContract {
                version_argument: VERSION_ARGUMENTS
                    .iter()
                    .find(|(tool, _)| *tool == tool_name)
                    .map(|(_, argument)| argument.to_string()),
                binding_argument: d.binding_argument.map(str::to_string),
                approval_summary: d
                    .approval_summary
                    .map(|names| names.iter().map(|n| n.to_string()).collect()),
            })
            .unwrap_or_default()
    }

    /// Validates that `args` satisfies the input contract for `tool_name`.
    ///
    /// Returns `Ok(())` when all required fields are present and non-null.
    /// Returns `Err(message)` with a human-readable description of the first
    /// missing or null field; the caller maps this to the appropriate error type.
    ///
    /// An additional semantic check is applied to `cmd.run`: the `command`
    /// value must be a non-empty, non-whitespace-only string so that the
    /// Dispatch Protocol never spawns a shell with a blank command.
    pub fn validate(tool_name: &str, args: &Value) -> Result<(), String> {
        for field in Self::required_fields(tool_name) {
            let present = args.get(*field).map(|v| !v.is_null()).unwrap_or(false);
            if !present {
                return Err(format!(
                    "required field '{field}' is missing or null for tool '{tool_name}'"
                ));
            }
        }

        // Semantic constraint: a whitespace-only command produces a no-op or
        // provokes confusing shell errors; reject it before dispatch.
        if tool_name == "cmd.run"
            && args
                .get("command")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
        {
            return Err("'command' must be a non-empty string for 'cmd.run'".to_string());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_tool_policy_allowlist() {
        let policy = ToolPolicy {
            allowed_tools: vec!["filesystem.*".to_string(), "web-search.search".to_string()],
            denied_tools: vec!["filesystem.delete".to_string()],
            allowed_paths: vec![PathBuf::from("/workspace")],
            deny_path_traversal: true,
            allowed_domains: vec!["rust-lang.org".to_string()],
            max_calls_per_execution: 10,
            max_calls_per_tool: HashMap::new(),
            timeout_per_call: Duration::from_secs(30),
        };

        let args_read = json!({"path": "/workspace/test.txt"});
        assert!(policy
            .validate_invocation("filesystem.read", &args_read, 0)
            .is_ok());

        let args_delete = json!({"path": "/workspace/test.txt"});
        let result = policy.validate_invocation("filesystem.delete", &args_delete, 0);
        assert!(matches!(
            result,
            Err(PolicyViolation::ToolExplicitlyDenied { .. })
        ));

        let args_unknown = json!({});
        let result = policy.validate_invocation("unknown.tool", &args_unknown, 0);
        assert!(matches!(
            result,
            Err(PolicyViolation::ToolNotAllowed { .. })
        ));
    }

    #[test]
    fn test_tool_policy_filesystem_boundaries() {
        let policy = ToolPolicy {
            allowed_tools: vec!["filesystem.*".to_string()],
            denied_tools: vec![],
            allowed_paths: vec![PathBuf::from("/workspace")],
            deny_path_traversal: true,
            allowed_domains: vec![],
            max_calls_per_execution: 10,
            max_calls_per_tool: HashMap::new(),
            timeout_per_call: Duration::from_secs(30),
        };

        let args_outside = json!({"path": "/etc/passwd"});
        let result = policy.validate_invocation("filesystem.read", &args_outside, 0);
        assert!(matches!(
            result,
            Err(PolicyViolation::PathOutsideBoundary { .. })
        ));

        let args_traversal = json!({"path": "/workspace/../etc/passwd"});
        let result = policy.validate_invocation("filesystem.read", &args_traversal, 0);
        assert!(matches!(
            result,
            Err(PolicyViolation::PathTraversalAttempt { .. })
        ));
    }

    /// `fs.search` requires its needle and nothing else (AEGIS ADR-145 S1,
    /// T2).
    #[test]
    fn fs_search_core_fs_search_requires_only_its_needle() {
        assert_eq!(ToolInputContract::required_fields("fs.search"), &["needle"]);
        assert_eq!(
            ToolInputContract::validate("fs.search", &json!({"path": "/workspace"})).unwrap_err(),
            "required field 'needle' is missing or null for tool 'fs.search'"
        );
    }

    #[test]
    fn test_tool_input_contract_requires_execution_id_for_task_logs() {
        assert_eq!(
            ToolInputContract::required_fields("aegis.task.logs"),
            &["execution_id"]
        );

        let validation = ToolInputContract::validate("aegis.task.logs", &json!({}));
        assert!(validation.is_err());
        assert_eq!(
            validation.unwrap_err(),
            "required field 'execution_id' is missing or null for tool 'aegis.task.logs'"
        );

        assert!(ToolInputContract::validate(
            "aegis.task.logs",
            &json!({"execution_id":"00000000-0000-0000-0000-000000000000"})
        )
        .is_ok());
    }

    #[test]
    fn test_tool_input_contract_requires_execution_id_for_workflow_status() {
        assert_eq!(
            ToolInputContract::required_fields("aegis.workflow.status"),
            &["execution_id"]
        );

        let validation = ToolInputContract::validate("aegis.workflow.status", &json!({}));
        assert!(validation.is_err());
        assert_eq!(
            validation.unwrap_err(),
            "required field 'execution_id' is missing or null for tool 'aegis.workflow.status'"
        );

        assert!(ToolInputContract::validate(
            "aegis.workflow.status",
            &json!({"execution_id":"00000000-0000-0000-0000-000000000000"})
        )
        .is_ok());
    }
}
