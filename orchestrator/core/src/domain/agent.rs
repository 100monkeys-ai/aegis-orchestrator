// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Agent Domain Types (BC-1, AGENTS.md §Agent Domain)
//!
//! Defines the `Agent` aggregate root and the `AgentManifest` value object that
//! declares all agent capabilities, constraints, and execution strategy.
//!
//! ## Key Types
//!
//! | Type | Description |
//! |------|-------------|
//! | [`AgentId`] | UUID newtype uniquely identifying an agent definition |
//! | [`Agent`] | Aggregate root tracking manifest + lifecycle status |
//! | [`AgentManifest`] | Kubernetes-style YAML config (`apiVersion/kind/metadata/spec`) |
//! | [`AgentSpec`] | Parsed `spec` stanza: runtime, security, validation, resources |
//! | [`SecurityConfig`] | Inline security policy from the manifest |
//! | [`VolumeSpec`] | Volume declaration in `spec.volumes[]` |
//!
//! ## Manifest Schema
//!
//! # Code Quality Principles
//!
//! - Validate agent manifests before they cross into runtime or persistence code.
//! - Keep the manifest model declarative and free of transport concerns.
//! - Fail closed on missing runtime, security, or resource requirements.
//!
//! ```yaml
//! apiVersion: aegis.ai/v1
//! kind: Agent
//! metadata:
//!   name: code-reviewer
//! spec:
//!   runtime:
//!     language: python
//!     version: "3.11"
//!     model: default   # alias resolved to a real model in aegis-config.yaml
//!   security:
//!     network:
//!       egress:
//!         - { host: github.com, ports: [443], protocol: tls }
//!   resources:
//!     max_iterations: 5
//!     timeout_seconds: 300
//! ```
//!
//! See AGENTS.md §Agent Domain ubiquitous language.

pub use crate::domain::shared_kernel::{AgentId, ImagePullPolicy};

use crate::domain::tenant::TenantId;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Visibility scope for an agent definition (ADR-076 / ADR-097).
///
/// Scope determines which principals can discover and execute an agent.
/// Scope is mutable via explicit promote/demote operations (not via save).
///
/// Two-level hierarchy (broadest to narrowest): Global > Tenant
///
/// Invariants:
/// - `Global` agents MUST have `tenant_id == TenantId::system()`.
/// - `Tenant` agents belong to a single tenant.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentScope {
    /// Platform-wide: visible to all tenants, managed by operators.
    /// Stored with `tenant_id = "aegis-system"`.
    Global,

    /// Tenant-wide: visible to all users within the owning tenant.
    #[default]
    Tenant,
}

impl AgentScope {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            AgentScope::Global => "global",
            AgentScope::Tenant => "tenant",
        }
    }
}

impl std::fmt::Display for AgentScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_db_str())
    }
}

impl std::str::FromStr for AgentScope {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "global" => Ok(AgentScope::Global),
            "tenant" => Ok(AgentScope::Tenant),
            _ => Err(anyhow::anyhow!("unknown scope: {s}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: AgentId,
    #[serde(default)]
    pub tenant_id: TenantId,
    #[serde(default)]
    pub scope: AgentScope,
    pub name: String,
    pub manifest: AgentManifest,
    pub status: AgentStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Kubernetes-style Agent Manifest (v1.0)
/// Follows spec: MANIFEST_SPEC_V1.md
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentManifest {
    /// API version (e.g., "100monkeys.ai/v1")
    #[serde(rename = "apiVersion")]
    pub api_version: String,

    /// Resource kind (must be "Agent")
    pub kind: String,

    /// Kubernetes-style metadata
    pub metadata: ManifestMetadata,

    /// Agent specification
    pub spec: AgentSpec,
}

/// Kubernetes-style metadata
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct ManifestMetadata {
    /// Unique agent name (DNS label format)
    pub name: String,

    /// Manifest schema version (semantic versioning)
    pub version: String,

    /// Optional human-readable description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Optional labels for categorization
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub labels: std::collections::HashMap<String, String>,

    /// Optional annotations (non-identifying metadata)
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub annotations: std::collections::HashMap<String, String>,
}

/// Agent specification (the main configuration)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct AgentSpec {
    /// Runtime configuration
    pub runtime: RuntimeConfig,

    /// Optional task definition
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskConfig>,

    /// Optional context attachments
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<ContextItem>,

    // Zaru ADR-0055 D5, D16. The doc comment below is the manifest schema's
    // description, text a person and a model read, so it names no record.
    /// The services a person's binding fills for this agent's executions: a
    /// declared context the dispatch fills with a binding brings that
    /// service's tools, as the service lists them for the binding's token,
    /// without `tools` naming them; a required one with no binding chosen
    /// refuses the execution at start. Not the prompt attachments of
    /// `context`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contexts: Vec<ContextDeclaration>,

    /// Optional execution strategy
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionStrategy>,

    /// Optional security permissions
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<SecurityConfig>,

    /// A recommended timing for a schedule of this agent: offered when a
    /// person makes one, never acted on by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_schedule: Option<crate::domain::schedule::DefaultSchedule>,

    /// Optional tools/MCP servers
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,

    // AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4 (d). The doc
    // comment below is the manifest schema's text, so it names no record.
    /// One of your profiles, by id, that bounds every run of this agent: a
    /// run may use only the tools and connections both this profile and the
    /// profile it was started on allow. A run started by someone who does
    /// not own this profile is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<uuid::Uuid>,

    /// Optional environment variables
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub env: std::collections::HashMap<String, String>,

    /// Optional volume mounts
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeSpec>,

    /// Optional advanced configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advanced: Option<AdvancedConfig>,

    /// Optional JSON Schema describing execution inputs.
    /// Used by the Zaru client context panel to render typed form fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,

    /// Optional named security context for this agent's executions.
    /// When set, overrides the caller's context at runtime.
    /// Only `aegis-system-*` names permitted; only Operators/ServiceAccounts may set this.
    #[serde(
        rename = "security_context",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub security_context: Option<String>,

    /// Optional egress handler fired after execution completes.
    ///
    /// When set, the [`crate::application::output_handler_service::OutputHandlerService`]
    /// invokes this handler immediately after `ExecutionCompleted` is published.
    /// If `required` is `true` and the handler fails, the execution is marked failed.
    #[serde(
        rename = "output_handler",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,

    // AEGIS ADR-005 O7, O7a. The doc comment below is the manifest schema's
    // text, so it names no record.
    /// The program this agent carries: files written once, when the agent is
    /// made, placed read-only under `/opt/aegis/program` in every container
    /// of its executions, with the execution's input at
    /// `/opt/aegis/program/input.json`. The agent runs it with `cmd.run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<ProgramSpec>,
}

/// The tool call an execution must make before a text answer completes it
/// (AEGIS ADR-135 D5, ADR-005 O7e).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallRequirement {
    /// A text answer completes the try.
    None,
    /// At least one tool call first (`spec.execution.require_tool_call`).
    AnyTool,
    /// A successful `cmd.run` of the agent's own program (`spec.program.run`).
    RunProgram(String),
}

impl ToolCallRequirement {
    /// What `manifest` requires: its program's run command when it carries
    /// one, otherwise any tool call when `spec.execution.require_tool_call`.
    pub fn of(manifest: &AgentManifest) -> Self {
        if let Some(program) = &manifest.spec.program {
            return Self::RunProgram(program.run.clone());
        }
        let required = manifest
            .spec
            .execution
            .as_ref()
            .is_some_and(|execution| execution.require_tool_call);
        if required {
            Self::AnyTool
        } else {
            Self::None
        }
    }
}

/// Where an agent's program is placed in each container of its executions.
pub const PROGRAM_DIR: &str = "/opt/aegis/program";

/// The file, under [`PROGRAM_DIR`], that holds the execution's input.
pub const PROGRAM_INPUT_FILE: &str = "input.json";

/// The most bytes an agent's program files may hold together.
pub const PROGRAM_MAX_BYTES: usize = 256 * 1024;

// AEGIS ADR-005 O7a; the doc comments are the manifest schema's text.
/// The program an agent carries: its files, the command line that runs it,
/// and an input it is run on when the agent is created or updated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgramSpec {
    /// The program's files, each placed at `/opt/aegis/program/<path>`.
    pub files: Vec<ProgramFile>,
    /// The command line that runs the program, for example
    /// `python /opt/aegis/program/solve.py`.
    pub run: String,
    /// An input the program is run on when the agent is created or updated;
    /// the agent is refused when the program exits non-zero or prints nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_input: Option<serde_json::Value>,
}

/// One file of an agent's program.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgramFile {
    /// The file's path, relative to `/opt/aegis/program`.
    pub path: String,
    /// The file's text.
    pub content: String,
    /// Whether the file is executable (mode 0755; otherwise 0644).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

impl ProgramSpec {
    /// Why this program cannot be carried, or `None` when it can (O7a).
    /// `tools` is the agent's `spec.tools`: the agent runs its program with
    /// `cmd.run`, so it must declare it.
    pub fn refusal(&self, tools: &[String]) -> Option<String> {
        if self.files.is_empty() {
            return Some("spec.program: it carries no files".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        let mut total = 0usize;
        for file in &self.files {
            let path = file.path.as_str();
            if path.trim().is_empty() {
                return Some("spec.program: a file has an empty path".to_string());
            }
            if path.starts_with('/') {
                return Some(format!(
                    "spec.program: the file path '{path}' must be relative to {PROGRAM_DIR}"
                ));
            }
            if path
                .split('/')
                .any(|segment| segment == ".." || segment == "." || segment.is_empty())
            {
                return Some(format!(
                    "spec.program: the file path '{path}' must not contain '..', '.' or an empty segment"
                ));
            }
            if path == PROGRAM_INPUT_FILE {
                return Some(format!(
                    "spec.program: the file path '{PROGRAM_INPUT_FILE}' is where the execution's input is placed"
                ));
            }
            if !seen.insert(path) {
                return Some(format!(
                    "spec.program: the file path '{path}' is declared twice"
                ));
            }
            total = total.saturating_add(file.content.len());
        }
        if total > PROGRAM_MAX_BYTES {
            return Some(format!(
                "spec.program: its files hold {total} bytes, over the {PROGRAM_MAX_BYTES}-byte limit"
            ));
        }
        if self.run.trim().is_empty() {
            return Some("spec.program: run is empty".to_string());
        }
        if !tools.iter().any(|tool| tool == "cmd.run") {
            return Some(
                "spec.program: an agent carrying a program must declare cmd.run in spec.tools to run it"
                    .to_string(),
            );
        }
        None
    }
}

// Zaru ADR-0055 D5, D16; NN ADR-0198 (the former name); the doc comment is the manifest schema's text.
/// One service an agent declares as a context, named as the node names the
/// remote server (`seal_gateway.remote_servers`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ContextDeclaration {
    /// The service, today `carbon-forge` (its former name `nuclear-notes` is still accepted).
    pub service: String,
    /// Whether an execution with no binding chosen for the service is
    /// refused at start.
    #[serde(default)]
    pub required: bool,
}

/// Whether a filled declared context `service` brings every tool of its
/// server to a run whose manifest declares `tools` (Zaru ADR-0055 D16, its
/// Update of 2026-10-12): only when `tools` names no tool of that server.
/// When it names some, the run sees exactly those. `<service>.*` names the
/// whole server and does not narrow it.
pub fn context_brings_whole_server(service: &str, tools: &[String]) -> bool {
    let prefix = format!("{service}.");
    let whole = format!("{service}.*");
    !tools
        .iter()
        .any(|tool| tool.starts_with(&prefix) && *tool != whole)
}

/// Add `<service>.*` to a SEAL session's tool patterns for each context
/// `declared` that `contexts` fills with a binding and whose server the
/// patterns name no tool of ([`context_brings_whole_server`]; Zaru ADR-0055
/// D16), so the session's patterns and the run's tool list agree. Patterns
/// that already allow every tool are left as they are.
pub fn add_filled_context_patterns(
    patterns: &mut Vec<String>,
    declared: &[ContextDeclaration],
    contexts: &crate::domain::execution::ExecutionContexts,
) {
    if patterns.iter().any(|pattern| pattern == "*") {
        return;
    }
    for context in declared {
        let service = context.service.trim();
        let pattern = format!("{service}.*");
        if contexts.is_filled(service)
            && context_brings_whole_server(service, patterns)
            && !patterns.contains(&pattern)
        {
            patterns.push(pattern);
        }
    }
}

/// Runtime configuration
///
/// Supports two mutually exclusive runtime modes:
/// - **StandardRuntime**: language + version (resolved to official Docker image)
/// - **CustomRuntime**: image (user-supplied fully-qualified container image)
///
/// Validation ensures exactly one mode is specified (not both).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct RuntimeConfig {
    /// Programming language (python, javascript, typescript, rust, go)
    /// Mutually exclusive with `image` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,

    /// Language version (e.g., "3.11", "20", "1.75")
    /// Mutually exclusive with `image` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,

    /// Custom Docker image reference (fully-qualified: registry/repo:tag)
    /// Mutually exclusive with `language` + `version` fields.
    /// Example: "ghcr.io/myorg/agent:v1.0.0"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    /// Image pull policy (Always, IfNotPresent, Never)
    /// Controls whether the runtime image is pulled from registry.
    #[serde(default = "default_image_pull_policy")]
    pub image_pull_policy: ImagePullPolicy,

    /// Optional isolation mode (inherit, firecracker, docker, process)
    #[serde(default = "default_isolation")]
    pub isolation: String,

    /// LLM model alias for this agent's primary LLM calls.
    /// Maps to a concrete provider + model in `aegis-config.yaml`.
    /// Standard aliases: `default`, `fast`, `smart`, `cheap`, `local`.
    #[serde(default = "default_model_alias")]
    pub model: String,

    /// Optional temperature override for this agent's LLM calls.
    /// Lower values (0.1-0.3) for deterministic agents (judges, validators).
    /// Higher values (0.5-0.7) for creative agents (generators).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
}

/// A manifest [`AgentManifest::validate`] refuses: the caller's manifest is
/// wrong, so a REST create or update answers it 422 with this sentence
/// (ITEM-65).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRefusal(pub String);

impl std::fmt::Display for ManifestRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ManifestRefusal {}

/// A security context an agent manifest may not name (AEGIS ADR-102 D3,
/// ITEM-1472): one the registry does not hold, checked first and answered
/// 400, or one the caller may not give an agent, answered 403.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextRefusal {
    /// The registry holds no context of this name.
    Unknown(String),
    /// The caller may not name the context; the sentence says why.
    Forbidden(String),
}

impl std::fmt::Display for ContextRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(name) => write!(f, "Unknown security context: '{name}'"),
            Self::Forbidden(sentence) => write!(f, "Forbidden: {sentence}"),
        }
    }
}

impl std::error::Error for ContextRefusal {}

impl RuntimeConfig {
    /// Validate mutual exclusion: exactly one of (language+version) or (image) must be specified.
    pub fn validate(&self) -> Result<(), String> {
        let has_standard = self.language.is_some() && self.version.is_some();
        let has_language_without_version = self.language.is_some() && self.version.is_none();
        let has_version_without_language = self.version.is_some() && self.language.is_none();
        let has_custom = self.image.is_some();

        // Reject partial standard runtime specification
        if has_language_without_version {
            return Err("language requires version to be specified".to_string());
        }
        if has_version_without_language {
            return Err("version requires language to be specified".to_string());
        }

        // Enforce mutual exclusion
        if has_standard && has_custom {
            return Err(
                "cannot specify both image and language+version (mutually exclusive)".to_string(),
            );
        }

        // Require at least one
        if !has_standard && !has_custom {
            return Err(
                "must specify either standard runtime (language+version) or custom runtime (image)"
                    .to_string(),
            );
        }

        // Validate custom image format (must be fully-qualified)
        if let Some(img) = &self.image {
            if !img.contains('/') {
                return Err(
                    "image must be fully-qualified: registry/repo:tag (e.g., ghcr.io/org/image:v1.0)"
                        .to_string(),
                );
            }
        }

        Ok(())
    }

    /// Determine runtime type (standard or custom)
    pub fn runtime_type(&self) -> RuntimeType {
        if self.image.is_some() {
            RuntimeType::Custom
        } else {
            RuntimeType::Standard
        }
    }
}

/// Runtime type discriminator
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeType {
    /// AEGIS standard runtime (language + version pair)
    Standard,
    /// User-supplied custom runtime (Docker image)
    Custom,
}

/// Volume specification in agent manifest
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct VolumeSpec {
    /// Volume name (used as identifier)
    pub name: String,

    /// Storage class: "ephemeral" or "persistent"
    pub storage_class: String,

    /// New volume backend type (e.g., "seaweedfs", "opendal", "hostPath", "seal")
    /// Defaults to "seaweedfs" if omitted for backward compatibility.
    #[serde(default = "default_volume_type", rename = "type")]
    pub volume_type: String,

    /// External provider name (e.g., "s3", "gcs" for OpenDAL)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,

    /// Provider-specific configuration (bucket name, paths, etc)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,

    /// Mount path inside container
    pub mount_path: String,

    /// Access mode: "read-only" or "read-write"
    pub access_mode: String,

    /// Size limit (e.g., "1Gi", "500Mi")
    pub size_limit: String,

    /// TTL in hours (only for ephemeral volumes)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_hours: Option<u32>,
}

/// The host paths a tenant's manifest may name in a `hostPath` volume on
/// this node (zaru ITEM-1721). The default allows none, and it is the only
/// value on a shared platform node, where a host path reaches the container
/// socket, the orchestrator's config and secrets and other tenants' data
/// (zaru ITEM-1521). A local single-tenant node that opts in allows the
/// prefixes its owner lists, never a container socket, a directory it
/// refuses, a path holding one of them, or `/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantHostPaths {
    allow: Vec<String>,
    refuse: Vec<String>,
}

/// The container runtimes' sockets and their directories, which no tenant's
/// hostPath reaches whatever a node allows (zaru ITEM-1721).
const CONTAINER_SOCKET_PATHS: &[&str] = &[
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/var/run/podman",
    "/run/podman",
    "/var/run/containerd",
    "/run/containerd",
    "/run/user",
];

impl TenantHostPaths {
    /// A local single-tenant node's allowance: hostPath volumes under one of
    /// `allow`, clear of every one of `refuse` (the node's config and state
    /// directories).
    pub fn allowed_under(allow: Vec<String>, refuse: Vec<String>) -> Self {
        Self { allow, refuse }
    }

    /// Whether a tenant's hostPath volume may name `path`: an absolute plain
    /// path under an allowed prefix that neither lies in nor holds a
    /// container socket or a refused directory. `/` is never a prefix.
    pub fn admits(&self, path: &str) -> bool {
        if !path.starts_with('/') || crate::domain::storage::check_plain_storage_path(path).is_err()
        {
            return false;
        }
        let requested = path_segments(path);
        if requested.is_empty() {
            return false;
        }
        let overlaps = |other: &str| {
            let other = path_segments(other);
            !other.is_empty()
                && (segments_start_with(&requested, &other)
                    || segments_start_with(&other, &requested))
        };
        if CONTAINER_SOCKET_PATHS
            .iter()
            .copied()
            .chain(self.refuse.iter().map(String::as_str))
            .any(overlaps)
        {
            return false;
        }
        self.allow.iter().any(|prefix| {
            let prefix = path_segments(prefix);
            !prefix.is_empty() && segments_start_with(&requested, &prefix)
        })
    }
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect()
}

/// Whether `path` is `prefix` or lies under it, segment by segment.
fn segments_start_with(path: &[&str], prefix: &[&str]) -> bool {
    path.len() >= prefix.len() && path.iter().zip(prefix).all(|(a, b)| a == b)
}

impl VolumeSpec {
    /// Whether `tenant_id` may declare this volume (zaru ITEM-1521,
    /// ITEM-1721): the one predicate a deploy
    /// ([`AgentManifest::validate_for_tenant`]) and an execution's volume
    /// creation (`StandardVolumeService::create_volumes_for_execution`) both
    /// ask, so the deploy refuses what the mount would refuse.
    ///
    /// A hostPath volume names a plain storage path, and only the platform's
    /// own agents declare one, but for a path `host_paths` allows on a local
    /// single-tenant node. A seal volume names another node's volume, and
    /// only the platform's own agents declare one. Every other type is a
    /// tenant's to declare.
    pub fn admission(
        &self,
        tenant_id: &TenantId,
        host_paths: &TenantHostPaths,
    ) -> Result<(), String> {
        let refused = |unless: &str| {
            format!(
                "Volume '{}' is refused: a {} volume is declared by only the platform's own agents{unless}",
                self.name, self.volume_type
            )
        };
        match self.volume_type.as_str() {
            "hostPath" => {
                let path = self
                    .config
                    .as_ref()
                    .and_then(|config| config.get("path"))
                    .and_then(|value| value.as_str());
                if let Some(path) = path {
                    crate::domain::storage::check_plain_storage_path(path)
                        .map_err(|e| format!("Volume '{}' is refused: {e}", self.name))?;
                }
                if tenant_id.is_system() || path.is_some_and(|path| host_paths.admits(path)) {
                    Ok(())
                } else if host_paths.allow.is_empty() {
                    Err(refused(""))
                } else {
                    Err(refused(", or under a host path this node allows"))
                }
            }
            "seal" if !tenant_id.is_system() => Err(refused("")),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct TaskConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ContextItem {
    Text {
        content: String,
        description: Option<String>,
    },
    File {
        path: String,
        description: Option<String>,
    },
    Directory {
        path: String,
        description: Option<String>,
    },
    Url {
        url: String,
        description: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct ExecutionStrategy {
    #[serde(default)]
    pub mode: ExecutionMode,
    #[serde(default = "default_max_retries", alias = "max_iterations")]
    pub max_retries: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iteration_timeout: Option<String>,
    /// The bound on one of this agent's model calls, in seconds. Unwritten,
    /// the call is bounded by its model alias's `attempt_timeout_secs`, read
    /// from the node's configuration when the call is made, never by a number
    /// filled in here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation: Option<ValidationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_validation: Option<ValidationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryConfig>,
    /// Files an execution of this agent must leave in its workspace. Before
    /// an iteration counts as completed the supervisor reads each one from the
    /// execution's volume; a missing, short or wrong-prefix file fails the
    /// iteration, and a completed execution records each one it found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<DeclaredOutput>,
    // AEGIS ADR-135 D5, ADR-005 O7e; the doc comment is the manifest schema's text.
    /// Whether an execution must call a tool before it answers: a text answer
    /// with no tool call is sent back once with that requirement, then fails
    /// the try.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_tool_call: bool,
    // AEGIS ADR-141, Update of 2026-10-14, R4; the doc comment is the manifest schema's text.
    /// The most tool calls one try dispatches, counting every call the model
    /// asks for, refused ones included. A call past it is not run, and the
    /// try ends exhausted. 50 when unset.
    #[serde(
        default = "default_max_tool_calls",
        skip_serializing_if = "is_default_max_tool_calls"
    )]
    pub max_tool_calls: u32,
    // AEGIS ADR-141, Update of 2026-10-14, R3; the doc comment is the manifest schema's text.
    /// When a try's work is done: checked after every tool result, it ends
    /// the try with an answer the orchestrator writes from the files. Its one
    /// kind, `new_files: {under, count}`, holds when at least `count` files
    /// the execution created exist under `under`; both are templates over
    /// the workflow's blackboard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when: Option<DoneWhen>,
}

// AEGIS ADR-141, Update of 2026-10-14, R3; the doc comment is the manifest schema's text.
/// When a try's work is done (`spec.execution.done_when`). Its one kind is
/// `new_files`; any other key is refused.
///
/// # YAML example
/// ```yaml
/// done_when:
///   new_files:
///     under: "{{repository.path}}"
///     count: "1"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DoneWhen {
    pub new_files: NewFilesDone,
}

/// `done_when.new_files`: at least `count` files the execution created
/// (written by a tool of any of its tries, not deleted since) exist under
/// `under`. Both are templates rendered against the execution's
/// `context_overrides` (the workflow's blackboard).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewFilesDone {
    pub under: String,
    pub count: String,
}

/// One file an execution must produce: `spec.execution.outputs[]` in the
/// manifest, or an entry of a caller's `input.outputs` for one execution.
///
/// # YAML example
/// ```yaml
/// spec:
///   execution:
///     outputs:
///       - path: /workspace/report.pdf
///         min_bytes: 1024
///         magic: "%PDF"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclaredOutput {
    /// Absolute path inside the container: `/workspace` or under it.
    pub path: String,
    /// The fewest bytes the file may hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bytes: Option<u64>,
    /// The text the file must start with (UTF-8), for example `%PDF`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magic: Option<String>,
}

impl DeclaredOutput {
    /// Why this declaration cannot be checked, or `None` when it can: its
    /// path must be `/workspace` or under it (where every mount lives), and a
    /// `magic` must not be empty.
    pub fn refusal(&self) -> Option<String> {
        let path = self.path.as_str();
        let under_workspace =
            path.starts_with("/workspace/") && !path.split('/').any(|segment| segment == "..");
        if !under_workspace {
            return Some(format!(
                "declared output '{path}' must be a file under /workspace"
            ));
        }
        if self.magic.as_deref() == Some("") {
            return Some(format!(
                "declared output '{path}' has an empty magic; give the text the file starts with, or none"
            ));
        }
        None
    }
}

impl Default for ExecutionStrategy {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::Iterative,
            max_retries: default_max_retries(),
            iteration_timeout: None,
            llm_timeout_seconds: None,
            validation: None,
            tool_validation: None,
            delivery: None,
            outputs: Vec::new(),
            require_tool_call: false,
            max_tool_calls: default_max_tool_calls(),
            done_when: None,
        }
    }
}

impl ExecutionStrategy {
    // AEGIS ADR-005, Update of 2026-10-21, E1 and E2: every reader of the
    // count of tries calls this, on `spec.execution` or the default strategy.
    /// How many tries an execution of this strategy runs at most: one for
    /// `one-shot`, whatever `max_retries` says; `max_retries` for
    /// `iterative`.
    pub fn tries(&self) -> u32 {
        match self.mode {
            ExecutionMode::OneShot => 1,
            ExecutionMode::Iterative => self.max_retries,
        }
    }
}

// AEGIS ADR-005, Update of 2026-10-21, E3: a manifest that omits `mode` runs
// up to its `max_retries`; only a written `one-shot` runs once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    OneShot,
    #[default]
    Iterative,
}

/// Specification for a single validation step in the ordered pipeline.
///
/// Used in `spec.execution.validation` as an ordered list. Each entry is evaluated
/// in sequence; a step whose `min_score` is not met causes the iteration to be marked
/// as failed and triggers the refinement loop.
///
/// `semantic` and `multi_judge` variants spawn isolated child executions.
///
/// # YAML example
/// ```yaml
/// spec:
///   execution:
///     validation:
///       - type: exit_code
///         expected: 0
///       - type: json_schema
///         schema:
///           type: object
///           required: [result]
///       - type: semantic
///         judge_agent: output-judge
///         criteria: "Output must be idiomatic Rust with no unsafe blocks"
///         min_score: 0.8
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ValidatorSpec {
    /// Passes when the agent's last exit code matches `expected` (default 0).
    ExitCode {
        #[serde(default)]
        expected: i32,
        #[serde(default = "default_min_score_full")]
        min_score: f64,
    },
    /// Validates the agent's output against a JSON Schema document.
    JsonSchema {
        schema: serde_json::Value,
        #[serde(default = "default_min_score_full")]
        min_score: f64,
    },
    /// Validates the agent's output with a regular expression.
    Regex {
        pattern: String,
        /// Which output stream to match against: `"stdout"` (default) or `"stderr"`.
        #[serde(default = "default_stdout_target")]
        target: String,
        #[serde(default = "default_min_score_full")]
        min_score: f64,
    },
    /// Spawns a judge agent as a child execution to semantically evaluate output.
    ///
    /// The judge agent is looked up by name in the agent registry and returns a
    /// score from 0.0 to 1.0 with a confidence.
    Semantic {
        /// Name of the judge agent to spawn (must be a deployed agent).
        judge_agent: String,
        /// Human-readable description of the evaluation criteria passed to the judge.
        criteria: String,
        /// Minimum passing score (0.0–1.0). Default: 0.7.
        #[serde(default = "default_semantic_min_score")]
        min_score: f64,
        /// Minimum confidence required; scores below this threshold are treated as fails.
        #[serde(default)]
        min_confidence: f64,
        /// Timeout in seconds waiting for the judge execution to complete.
        #[serde(default = "default_validation_timeout")]
        timeout_seconds: u64,
    },
    /// Spawns multiple judge agents in parallel and aggregates their verdicts.
    MultiJudge {
        /// Names of judge agents to spawn (must be deployed agents).
        judges: Vec<String>,
        /// Consensus strategy used to combine individual judge scores.
        #[serde(default = "default_consensus_strategy")]
        #[schemars(skip)]
        consensus: crate::domain::workflow::ConsensusStrategy,
        /// Minimum number of judges that must complete for a valid result.
        #[serde(default = "default_one")]
        min_judges_required: usize,
        /// Human-readable description of the evaluation criteria passed to each judge.
        criteria: String,
        /// Minimum passing score (0.0–1.0). Default: 0.7.
        #[serde(default = "default_semantic_min_score")]
        min_score: f64,
        /// Minimum confidence required; scores below this threshold are treated as fails.
        #[serde(default)]
        min_confidence: f64,
        /// Timeout in seconds waiting for all judge executions to complete.
        #[serde(default = "default_validation_timeout")]
        timeout_seconds: u64,
    },
}

/// Ordered list of validation steps executed after each iteration.
///
/// Steps run in declaration order; the first step that fails prevents subsequent
/// steps from running and marks the iteration for refinement.
pub type ValidationConfig = Vec<ValidatorSpec>;

/// Whether the agent is labelled a judge (`role: judge`).
pub fn is_labelled_judge(manifest: &AgentManifest) -> bool {
    manifest.metadata.labels.get("role").map(String::as_str) == Some("judge")
}

/// The verdict schema of a judge: an agent labelled `role: judge` whose
/// `spec.execution.validation` holds a `json_schema` step answers that step's
/// schema (the first such step). Any other agent answers none.
pub fn judge_verdict_schema(manifest: &AgentManifest) -> Option<&serde_json::Value> {
    if !is_labelled_judge(manifest) {
        return None;
    }
    manifest
        .spec
        .execution
        .as_ref()?
        .validation
        .as_ref()?
        .iter()
        .find_map(|step| match step {
            ValidatorSpec::JsonSchema { schema, .. } => Some(schema),
            _ => None,
        })
}

fn default_min_score_full() -> f64 {
    1.0
}
fn default_semantic_min_score() -> f64 {
    0.7
}
fn default_stdout_target() -> String {
    "stdout".to_string()
}
fn default_one() -> usize {
    1
}
fn default_consensus_strategy() -> crate::domain::workflow::ConsensusStrategy {
    crate::domain::workflow::ConsensusStrategy::WeightedAverage
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct DeliveryConfig {
    pub destinations: Vec<DeliveryDestination>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct DeliveryDestination {
    pub name: String,
    pub condition: DeliveryCondition,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformConfig>,
    #[serde(flatten)]
    pub config: DeliveryType,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryCondition {
    OnSuccess,
    OnFailure,
    Always,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct TransformConfig {
    pub script: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_validation_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DeliveryType {
    Email { email: EmailConfig },
    Webhook { webhook: WebhookConfig },
    Rest { rest: RestConfig },
    Sms { sms: SmsConfig },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct EmailConfig {
    pub to: String,
    pub subject: String,
    pub body_template: Option<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct WebhookConfig {
    pub url: String,
    #[serde(default = "default_post")]
    pub method: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    pub body: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct RestConfig {
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    pub body: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct SmsConfig {
    pub to: String,
    pub message: String,
}

/// The fields of `spec.security`, as [`SecurityConfig`] reads them.
const SECURITY_FIELDS: [&str; 3] = ["network", "filesystem", "resources"];

/// Why a manifest whose `spec.security` has the fields `named` is refused at
/// registration (AEGIS ADR-169 D1), or `None` when each is one of its own. A
/// network written under another name would otherwise be taken as none.
///
/// It is asked where a manifest is registered and not where one is read back:
/// a stored agent stays readable.
pub fn unknown_security_field<'a>(named: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let unknown = named
        .into_iter()
        .find(|field| !SECURITY_FIELDS.contains(field))?;
    Some(if unknown.contains("network") || unknown == "egress" {
        format!(
            "spec.security.{unknown} is not a field: what the agent may reach is spec.security.network, {{egress: [...]}}"
        )
    } else {
        format!(
            "spec.security.{unknown} is not a field: spec.security takes {}",
            SECURITY_FIELDS.join(", ")
        )
    })
}

/// Security configuration (renamed from PermissionsConfig to match spec)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
// A manifest checked before it is registered gets registration's answer.
#[schemars(deny_unknown_fields)]
pub struct SecurityConfig {
    /// What the agent's own processes may reach through the network layer:
    /// hosts, ports and protocols. No block means no egress. The
    /// orchestrator's tools are governed by their own policy, not this one.
    #[serde(
        default,
        skip_serializing_if = "crate::domain::network_policy::NetworkPolicy::is_empty"
    )]
    pub network: crate::domain::network_policy::NetworkPolicy,
    #[serde(default)]
    pub filesystem: FilesystemPolicy,
    #[serde(default)]
    pub resources: ResourceLimits,
}

/// Filesystem access policy
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default, JsonSchema)]
pub struct FilesystemPolicy {
    /// Readable paths
    #[serde(default)]
    pub read: Vec<String>,

    /// Writable paths
    #[serde(default)]
    pub write: Vec<String>,

    /// Read-only mode
    #[serde(default)]
    pub read_only: bool,
}

/// Resource limits
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct ResourceLimits {
    /// CPU quota in millicores (1000 = 1 CPU core)
    #[serde(default = "default_cpu")]
    pub cpu: u32,

    /// Memory limit (human-readable: "512Mi", "1Gi", "2G")
    #[serde(default = "default_memory")]
    pub memory: String,

    /// Disk space limit
    #[serde(default = "default_disk")]
    pub disk: String,

    /// Execution timeout (human-readable duration or seconds)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
}

impl ResourceLimits {
    /// Parse the `timeout` field (e.g., "60s", "5m", "1h") to seconds.
    ///
    /// Supported suffixes: `s` (seconds), `m` (minutes), `h` (hours).
    /// Bare integers are treated as seconds.
    /// Returns `None` if `timeout` is unset or cannot be parsed.
    pub fn parse_timeout_seconds(&self) -> Option<u64> {
        let raw = self.timeout.as_deref()?;
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if raw.ends_with('h') {
            raw.trim_end_matches('h')
                .trim()
                .parse::<u64>()
                .ok()
                .map(|v| v * 3600)
        } else if raw.ends_with('m') {
            raw.trim_end_matches('m')
                .trim()
                .parse::<u64>()
                .ok()
                .map(|v| v * 60)
        } else if raw.ends_with('s') {
            raw.trim_end_matches('s').trim().parse::<u64>().ok()
        } else {
            raw.parse::<u64>().ok()
        }
    }

    /// Parse memory/disk string (e.g., "512Mi", "1Gi") to bytes
    /// Returns None if parsing fails
    pub fn parse_size_to_bytes(size_str: &str) -> Option<u64> {
        let size_str = size_str.trim();
        if size_str.ends_with("Gi") {
            size_str
                .trim_end_matches("Gi")
                .parse::<u64>()
                .ok()
                .map(|v| v * 1024 * 1024 * 1024)
        } else if size_str.ends_with("Mi") {
            size_str
                .trim_end_matches("Mi")
                .parse::<u64>()
                .ok()
                .map(|v| v * 1024 * 1024)
        } else if size_str.ends_with("Ki") {
            size_str
                .trim_end_matches("Ki")
                .parse::<u64>()
                .ok()
                .map(|v| v * 1024)
        } else {
            size_str.parse::<u64>().ok()
        }
    }

    /// Get memory limit in bytes
    pub fn memory_bytes(&self) -> Option<u64> {
        Self::parse_size_to_bytes(&self.memory)
    }

    /// Get disk limit in bytes
    pub fn disk_bytes(&self) -> Option<u64> {
        Self::parse_size_to_bytes(&self.disk)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct AdvancedConfig {
    #[serde(default)]
    pub warm_pool_size: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_script: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheckConfig>,
    /// Custom bootstrap script path (for CustomRuntime only)
    /// If specified, orchestrator will use this script instead of default bootstrap.py
    /// The script must be present inside the custom container image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bootstrap_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct HealthCheckConfig {
    pub path: String,
    pub interval_seconds: u64,
    pub timeout_seconds: u64,
}

// MetadataConfig removed - now handled by ManifestMetadata in K8s format

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentStatus {
    Active,
    Paused,
    Archived,
    Failed,
}

// Defaults
fn default_volume_type() -> String {
    "seaweedfs".to_string()
}
fn default_max_retries() -> u32 {
    5
}
/// A try's call budget when the manifest sets none (AEGIS ADR-141, Update of
/// 2026-10-14, R4): the inner loop's fixed cap before it.
pub fn default_max_tool_calls() -> u32 {
    50
}
fn is_default_max_tool_calls(budget: &u32) -> bool {
    *budget == default_max_tool_calls()
}
fn default_validation_timeout() -> u64 {
    // 300 s, so a judge's LLM call (typically 30–120 s)
    // completes well within the polling window. The previous 30 s default caused
    // SemanticAgentValidator to time out before the judge finished, resulting in
    // Err(e) in the supervisor and missing Feedback: sections in subsequent prompts.
    300
}
fn default_post() -> String {
    "POST".to_string()
}
fn default_cpu() -> u32 {
    1000
}
fn default_memory() -> String {
    "512Mi".to_string()
}
fn default_disk() -> String {
    "1Gi".to_string()
}

fn default_isolation() -> String {
    "inherit".to_string()
}

fn default_model_alias() -> String {
    "default".to_string()
}

fn default_image_pull_policy() -> ImagePullPolicy {
    ImagePullPolicy::IfNotPresent
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            cpu: default_cpu(),
            memory: default_memory(),
            disk: default_disk(),
            timeout: None,
        }
    }
}

impl Agent {
    pub fn new(manifest: AgentManifest) -> Self {
        let now = Utc::now();
        Self {
            id: AgentId::new(),
            tenant_id: TenantId::default(),
            scope: AgentScope::default(),
            name: manifest.metadata.name.clone(),
            manifest,
            status: AgentStatus::Active,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn update_manifest(&mut self, manifest: AgentManifest) {
        self.name = manifest.metadata.name.clone();
        self.manifest = manifest;
        self.updated_at = Utc::now();
    }

    pub fn pause(&mut self) {
        self.status = AgentStatus::Paused;
        self.updated_at = Utc::now();
    }

    pub fn resume(&mut self) {
        self.status = AgentStatus::Active;
        self.updated_at = Utc::now();
    }

    pub fn archive(&mut self) {
        self.status = AgentStatus::Archived;
        self.updated_at = Utc::now();
    }
}

impl AgentManifest {
    /// The supervisor's bound on an execution of this agent, in seconds: its
    /// `spec.security.resources.timeout`, or
    /// [`DEFAULT_EXECUTION_TIMEOUT_SECONDS`](crate::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS)
    /// when it gives none. `Supervisor::run_loop` ends the execution there.
    pub fn execution_bound_seconds(&self) -> u64 {
        self.spec
            .security
            .as_ref()
            .and_then(|security| security.resources.parse_timeout_seconds())
            .unwrap_or(crate::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS)
    }

    /// How many tries an execution of this agent runs at most: its
    /// `spec.execution`'s [`ExecutionStrategy::tries`], or the default
    /// strategy's when the manifest has none.
    pub fn tries(&self) -> u32 {
        match &self.spec.execution {
            Some(execution) => execution.tries(),
            None => ExecutionStrategy::default().tries(),
        }
    }

    /// Validate the manifest structure and constraints
    pub fn validate(&self) -> Result<(), String> {
        // Validate API version
        if self.api_version != "100monkeys.ai/v1" {
            return Err(format!(
                "Invalid apiVersion: expected '100monkeys.ai/v1', got '{}'",
                self.api_version
            ));
        }

        // Validate kind
        if self.kind != "Agent" {
            return Err(format!(
                "Invalid kind: expected 'Agent', got '{}'",
                self.kind
            ));
        }

        // Validate name format (DNS label: lowercase alphanumeric with hyphens)
        if self.metadata.name.is_empty() {
            return Err("metadata.name cannot be empty".to_string());
        }
        for ch in self.metadata.name.chars() {
            if !ch.is_ascii_lowercase() && !ch.is_ascii_digit() && ch != '-' {
                return Err(format!(
                    "Invalid metadata.name: '{}' must be lowercase alphanumeric with hyphens",
                    self.metadata.name
                ));
            }
        }
        if self.metadata.name.starts_with('-') || self.metadata.name.ends_with('-') {
            return Err(format!(
                "Invalid metadata.name: '{}' cannot start or end with hyphen",
                self.metadata.name
            ));
        }

        // The runtime's shape: language with version, or a fully-qualified
        // image alone (AEGIS ADR-044 clause 2, ADR-045 clause 3; ITEM-65).
        self.spec
            .runtime
            .validate()
            .map_err(|refusal| format!("spec.runtime: {refusal}"))?;

        // Execution strategy is optional and validated by its own invariants.
        // Its declared outputs are checked here (AEGIS ADR-005, Update of
        // 2026-10-06, O1).
        if let Some(execution) = &self.spec.execution {
            if let Some(refusal) = execution.outputs.iter().find_map(|output| output.refusal()) {
                return Err(format!("spec.execution.outputs: {refusal}"));
            }
        }

        // An agent declares no services, so a peer rule names none (AEGIS
        // ADR-169, Update of 2026-12-19, item 3).
        if let Some(peer) = self
            .spec
            .security
            .as_ref()
            .and_then(|security| security.network.peers.first())
        {
            return Err(format!(
                "spec.security.network's peer rule names service '{}', and an agent declares no services",
                peer.service
            ));
        }

        // What a manifest may open (AEGIS ADR-169, Update of 2026-12-24).
        if let Some(refusal) = self
            .spec
            .security
            .as_ref()
            .and_then(|security| security.network.registration_refusal())
        {
            return Err(format!("spec.security.network: {refusal}"));
        }

        // The program an agent carries (AEGIS ADR-005 O7a).
        if let Some(program) = &self.spec.program {
            if let Some(refusal) = program.refusal(&self.spec.tools) {
                return Err(refusal);
            }
        }

        // Each declared context names a service, once (Zaru ADR-0055 D16).
        let mut services = std::collections::HashSet::new();
        for declared in &self.spec.contexts {
            let service = declared.service.trim();
            if service.is_empty() {
                return Err("spec.contexts: a context names no service".to_string());
            }
            if !services.insert(service) {
                return Err(format!(
                    "spec.contexts: the service '{service}' is declared twice"
                ));
            }
        }

        // A recommended schedule is held to a schedule's own timing rules
        // (AEGIS ADR-139 N2, N12).
        if let Some(default_schedule) = &self.spec.default_schedule {
            default_schedule
                .validate()
                .map_err(|refusal| format!("spec.default_schedule: {refusal}"))?;
        }

        // The parts and the depth of each template the orchestrator renders.
        let shape = crate::domain::template_shape::refusal;
        let task = self.spec.task.as_ref();
        if let Some(refusal) = task
            .and_then(|task| task.prompt_template.as_deref())
            .and_then(shape)
        {
            return Err(format!("spec.task.prompt_template: {refusal}"));
        }
        let execution = self.spec.execution.as_ref();
        if let Some(refusal) = execution
            .and_then(|execution| execution.done_when.as_ref())
            .and_then(|done| shape(&done.new_files.under).or_else(|| shape(&done.new_files.count)))
        {
            return Err(format!("spec.execution.done_when: {refusal}"));
        }
        let handler = self.spec.output_handler.as_ref();
        if let Some(refusal) = handler.and_then(|handler| handler.template_refusal()) {
            return Err(format!("spec.output_handler: {refusal}"));
        }

        // spec.task is required — an agent without a task block has no instruction and cannot run
        match &self.spec.task {
            None => {
                return Err(
                    "spec.task is required — agent must have a non-empty task.instruction"
                        .to_string(),
                );
            }
            Some(task) => match &task.instruction {
                None => {
                    return Err(
                        "spec.task.instruction is required — agent must have a non-empty task.instruction"
                            .to_string(),
                    );
                }
                Some(s) if s.trim().is_empty() => {
                    return Err(
                        "spec.task.instruction must not be empty — agent must have a non-empty task.instruction"
                            .to_string(),
                    );
                }
                _ => {}
            },
        }

        Ok(())
    }

    /// Each JSON Schema of the manifest, with the field it stands in: the
    /// input's, and those of the validation steps.
    pub fn schemas(&self) -> impl Iterator<Item = (&'static str, &serde_json::Value)> {
        let input = self.spec.input_schema.iter();
        let steps = self.spec.execution.iter();
        let steps = steps.flat_map(|e| [&e.validation, &e.tool_validation]);
        let output = steps.flatten().flatten().filter_map(|step| match step {
            ValidatorSpec::JsonSchema { schema, .. } => Some(schema),
            _ => None,
        });
        input
            .map(|schema| ("spec.input_schema", schema))
            .chain(output.map(|schema| ("spec.execution", schema)))
    }

    /// [`Self::validate`], then each declared volume held to
    /// [`VolumeSpec::admission`] for the tenant the manifest is deployed in
    /// (zaru ITEM-1521): a deploy or an update refuses the volume an
    /// execution would refuse to create, rather than storing an agent whose
    /// every run fails at the mount.
    pub fn validate_for_tenant(
        &self,
        tenant_id: &TenantId,
        host_paths: &TenantHostPaths,
    ) -> Result<(), String> {
        self.validate()?;
        // aegis-architecture ITEM-229: a schema that references anything
        // outside itself is refused when it is written, never stored.
        // So is one whose check would take too much work (ITEM-534), here and
        // in a validation step.
        for (field, schema) in self.schemas() {
            if let Some(refusal) = crate::domain::schema_reference::schema_refusal(field, schema) {
                return Err(refusal);
            }
        }
        for volume in &self.spec.volumes {
            volume
                .admission(tenant_id, host_paths)
                .map_err(|refusal| format!("spec.volumes: {refusal}"))?;
        }
        Ok(())
    }

    /// Get the runtime as a combined string (for standard runtimes)
    /// Returns None for custom runtimes (use image field instead)
    pub fn runtime_string(&self) -> Option<String> {
        match (&self.spec.runtime.language, &self.spec.runtime.version) {
            (Some(lang), Some(ver)) => Some(format!("{lang}:{ver}")),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A filled declared context adds no `<service>.*` when the patterns
    /// already name a tool of that service; with none named it still does.
    #[test]
    fn a_filled_context_adds_no_whole_server_pattern_when_a_tool_of_it_is_named() {
        let declared = vec![ContextDeclaration {
            service: "nuclear-notes".to_string(),
            required: true,
        }];
        let contexts =
            crate::domain::execution::ExecutionContexts::from_value(Some(&serde_json::json!({
                "nuclear-notes": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e"
            })));

        let mut named = vec!["nuclear-notes.pages.read".to_string()];
        add_filled_context_patterns(&mut named, &declared, &contexts);
        assert_eq!(named, vec!["nuclear-notes.pages.read"]);

        let mut unnamed = vec!["mail.read".to_string()];
        add_filled_context_patterns(&mut unnamed, &declared, &contexts);
        assert_eq!(unnamed, vec!["mail.read", "nuclear-notes.*"]);
    }

    fn make_manifest(name: &str) -> AgentManifest {
        AgentManifest {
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
                    instruction: Some("Do something useful".to_string()),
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
        }
    }

    // ── input_schema references at deploy (aegis-architecture ITEM-229) ─────

    fn with_input_schema(schema: serde_json::Value) -> AgentManifest {
        let mut manifest = make_manifest("schema-agent");
        manifest.spec.input_schema = Some(schema);
        manifest
    }

    /// aegis-architecture ITEM-534: a schema whose check would never end is
    /// refused when it is deployed, as an input's and as a validation step's.
    #[test]
    fn a_schema_that_goes_round_in_place_is_refused_at_deploy() {
        let schema = serde_json::json!({ "not": { "$ref": "#" } });
        let step = serde_json::json!({
            "validation": [{ "type": "json_schema", "schema": schema }]
        });
        let mut validated = make_manifest("schema-agent");
        validated.spec.execution = Some(serde_json::from_value(step).unwrap());
        for (manifest, field) in [
            (with_input_schema(schema), "spec.input_schema:"),
            (validated, "spec.execution:"),
        ] {
            let refused = manifest
                .validate_for_tenant(&TenantId::consumer(), &TenantHostPaths::default())
                .expect_err("a schema that goes round in place is refused");
            assert!(refused.starts_with(field), "{refused}");
        }
    }

    /// aegis-architecture ITEM-229: an agent whose input_schema references
    /// anything outside itself (an http(s) URI, a file, a relative document)
    /// is refused when it is deployed or updated, so it is never stored; a
    /// local reference (`#/...`) is admitted. Stored definitions are not
    /// checked here: the run-time compile refuses those.
    #[test]
    fn an_input_schema_reference_outside_the_schema_is_refused_at_deploy() {
        for schema in [
            serde_json::json!({ "$ref": "http://169.254.169.254/latest/meta-data" }),
            serde_json::json!({ "properties": { "x": { "$ref": "file:///etc/node.json#/a" } } }),
            serde_json::json!({ "allOf": [{ "$ref": "other.json" }] }),
            serde_json::json!({ "$dynamicRef": "https://example.com/s.json#meta" }),
        ] {
            let refused = with_input_schema(schema.clone())
                .validate_for_tenant(&TenantId::consumer(), &TenantHostPaths::default())
                .expect_err("a reference outside the schema is refused");
            assert!(
                refused.starts_with("spec.input_schema:") && refused.contains("outside the schema"),
                "{schema}: {refused}"
            );
        }
        with_input_schema(serde_json::json!({
            "type": "object",
            "properties": { "goal": { "$ref": "#/$defs/goal" } },
            "$defs": { "goal": { "type": "string" } }
        }))
        .validate_for_tenant(&TenantId::consumer(), &TenantHostPaths::default())
        .expect("a local reference is admitted");
    }

    // ── Volume admission at deploy (zaru ITEM-1521, ITEM-1721) ───────────────

    fn volume(volume_type: &str, config: serde_json::Value) -> VolumeSpec {
        VolumeSpec {
            name: "data".to_string(),
            storage_class: "persistent".to_string(),
            volume_type: volume_type.to_string(),
            provider: None,
            config: Some(config),
            mount_path: "/data".to_string(),
            access_mode: "read-write".to_string(),
            size_limit: "1Gi".to_string(),
            ttl_hours: None,
        }
    }

    fn host_path(path: &str) -> VolumeSpec {
        volume("hostPath", serde_json::json!({ "path": path }))
    }

    fn seal_volume() -> VolumeSpec {
        volume(
            "seal",
            serde_json::json!({
                "node_id": "another-node",
                "volume_id": "6f0c2a8e-3b1d-4c5e-9f7a-1b2c3d4e5f60",
            }),
        )
    }

    fn with_volume(spec: VolumeSpec) -> AgentManifest {
        let mut manifest = make_manifest("volume-agent");
        manifest.spec.volumes = vec![spec];
        manifest
    }

    /// zaru ITEM-1521: a tenant's manifest naming a hostPath or seal volume
    /// is refused at deploy, not only when an execution mounts it.
    #[test]
    fn a_tenants_host_path_or_seal_volume_is_refused_at_deploy() {
        for tenant_id in [
            TenantId::consumer(),
            TenantId::for_consumer_user("item-1521").unwrap(),
        ] {
            for spec in [
                host_path("/aegis/volumes"),
                host_path("/aegis/../etc"),
                seal_volume(),
            ] {
                let volume_type = spec.volume_type.clone();
                let refused = with_volume(spec)
                    .validate_for_tenant(&tenant_id, &TenantHostPaths::default())
                    .expect_err("a tenant's hostPath or seal volume is refused at deploy");
                assert!(
                    refused.starts_with("spec.volumes: Volume 'data' is refused"),
                    "{tenant_id} {volume_type}: {refused}"
                );
            }
        }
    }

    /// The platform's own manifests keep their hostPath (at a plain path)
    /// and seal volumes (zaru ITEM-1521).
    #[test]
    fn a_platform_manifest_keeps_its_host_path_and_seal_volumes() {
        let none = TenantHostPaths::default();
        for spec in [host_path("/platform/data"), seal_volume()] {
            let volume_type = spec.volume_type.clone();
            with_volume(spec)
                .validate_for_tenant(&TenantId::system(), &none)
                .unwrap_or_else(|refusal| panic!("platform {volume_type}: {refusal}"));
        }
        let refused = with_volume(host_path("/aegis/../etc"))
            .validate_for_tenant(&TenantId::system(), &none)
            .expect_err("a dot segment is refused");
        assert!(refused.contains("not a plain"), "{refused}");
    }

    /// zaru ITEM-1721: a local single-tenant node that opts in admits a
    /// tenant's hostPath only under an allowed prefix, never the container
    /// socket, a refused directory, a path holding either, or `/`; a seal
    /// volume stays refused, and with no allow-list nothing changes.
    #[test]
    fn a_local_single_tenant_node_admits_only_its_allowed_host_paths() {
        let allowed = TenantHostPaths::allowed_under(
            vec!["/home/owner/projects".to_string(), "/var".to_string()],
            vec!["/var/lib/aegis".to_string()],
        );
        let tenant = TenantId::consumer();
        for path in [
            "/home/owner/projects",
            "/home/owner/projects/app",
            "/var/data",
        ] {
            with_volume(host_path(path))
                .validate_for_tenant(&tenant, &allowed)
                .unwrap_or_else(|refusal| panic!("{path} is under an allowed prefix: {refusal}"));
        }
        for path in [
            "/home/owner",
            "/home/owner/projects-other",
            "/home/owner/projects/../../.ssh",
            "projects/app",
            "/",
            "/var/run/docker.sock",
            "/var/run",
            "/var/lib/aegis/secrets",
            "/var/lib",
        ] {
            assert!(
                with_volume(host_path(path))
                    .validate_for_tenant(&tenant, &allowed)
                    .is_err(),
                "{path} is admitted"
            );
        }
        assert!(
            with_volume(volume("hostPath", serde_json::json!({})))
                .validate_for_tenant(&tenant, &allowed)
                .is_err(),
            "a hostPath naming no path is admitted"
        );
        assert!(
            with_volume(seal_volume())
                .validate_for_tenant(&tenant, &allowed)
                .is_err(),
            "a tenant's seal volume is admitted"
        );
        assert!(
            with_volume(host_path("/home/owner/projects/app"))
                .validate_for_tenant(&tenant, &TenantHostPaths::default())
                .is_err(),
            "a node with no allow-list admits a tenant's hostPath"
        );
    }

    // ── AgentId ──────────────────────────────────────────────────────────────

    #[test]
    fn test_agent_id_new_is_unique() {
        let a = AgentId::new();
        let b = AgentId::new();
        assert_ne!(a, b);
    }

    #[test]
    fn test_agent_id_from_valid_string() {
        let id = AgentId::new();
        let s = id.0.to_string();
        let parsed = AgentId::from_string(&s).expect("should parse valid UUID");
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_agent_id_from_invalid_string() {
        assert!(AgentId::from_string("not-a-uuid").is_err());
    }

    #[test]
    fn test_agent_id_default() {
        let a = AgentId::default();
        let b = AgentId::default();
        assert_ne!(a, b, "default() should generate unique IDs");
    }

    // ── Agent lifecycle ───────────────────────────────────────────────────────

    #[test]
    fn test_agent_new_is_active() {
        let manifest = make_manifest("my-agent");
        let agent = Agent::new(manifest.clone());
        assert_eq!(agent.status, AgentStatus::Active);
        assert_eq!(agent.name, "my-agent");
        assert_eq!(agent.manifest, manifest);
    }

    #[test]
    fn test_agent_pause_and_resume() {
        let mut agent = Agent::new(make_manifest("test-agent"));
        agent.pause();
        assert_eq!(agent.status, AgentStatus::Paused);
        agent.resume();
        assert_eq!(agent.status, AgentStatus::Active);
    }

    #[test]
    fn test_agent_archive() {
        let mut agent = Agent::new(make_manifest("test-agent"));
        agent.archive();
        assert_eq!(agent.status, AgentStatus::Archived);
    }

    #[test]
    fn test_agent_update_manifest() {
        let mut agent = Agent::new(make_manifest("old-name"));
        let new_manifest = make_manifest("new-name");
        agent.update_manifest(new_manifest.clone());
        assert_eq!(agent.name, "new-name");
        assert_eq!(agent.manifest, new_manifest);
    }

    // ── AgentManifest validation ──────────────────────────────────────────────

    #[test]
    fn test_manifest_valid() {
        let manifest = make_manifest("my-agent");
        assert!(manifest.validate().is_ok());
    }

    /// Every template of a manifest is held to its shape when the manifest is
    /// checked, and the refusal names the field.
    #[test]
    fn a_manifests_templates_have_no_parts() {
        const PARTS: &str = "{{#*inline \"note\"}}a note{{/inline}}{{> note}}";

        let mut prompt = make_manifest("my-agent");
        prompt.spec.task.as_mut().unwrap().prompt_template = Some(PARTS.to_string());
        let err = prompt.validate().unwrap_err();
        assert!(err.starts_with("spec.task.prompt_template: "), "{err}");

        let mut handler = make_manifest("my-agent");
        handler.spec.output_handler = Some(
            serde_json::from_value(serde_json::json!({
                "type": "webhook",
                "url": "https://example.com/hook",
                "body_template": PARTS,
            }))
            .unwrap(),
        );
        let err = handler.validate().unwrap_err();
        assert!(err.starts_with("spec.output_handler: "), "{err}");

        for (under, count) in [(PARTS, "1"), ("/workspace", PARTS)] {
            let mut done = make_manifest("my-agent");
            let execution = done.spec.execution.get_or_insert_with(Default::default);
            execution.done_when = Some(DoneWhen {
                new_files: NewFilesDone {
                    under: under.to_string(),
                    count: count.to_string(),
                },
            });
            let err = done.validate().unwrap_err();
            assert!(err.starts_with("spec.execution.done_when: "), "{err}");
        }
    }

    #[test]
    fn test_manifest_invalid_api_version() {
        let mut manifest = make_manifest("my-agent");
        manifest.api_version = "wrong/v1".to_string();
        let err = manifest.validate().unwrap_err();
        assert!(err.contains("apiVersion"));
    }

    #[test]
    fn test_manifest_invalid_kind() {
        let mut manifest = make_manifest("my-agent");
        manifest.kind = "WrongKind".to_string();
        let err = manifest.validate().unwrap_err();
        assert!(err.contains("kind"));
    }

    #[test]
    fn test_manifest_empty_name() {
        let mut manifest = make_manifest("my-agent");
        manifest.metadata.name = "".to_string();
        let err = manifest.validate().unwrap_err();
        assert!(err.contains("name"));
    }

    #[test]
    fn test_manifest_uppercase_name_rejected() {
        let mut manifest = make_manifest("my-agent");
        manifest.metadata.name = "MyAgent".to_string();
        let err = manifest.validate().unwrap_err();
        assert!(err.contains("lowercase"));
    }

    #[test]
    fn test_manifest_leading_hyphen_rejected() {
        let mut manifest = make_manifest("my-agent");
        manifest.metadata.name = "-agent".to_string();
        let err = manifest.validate().unwrap_err();
        assert!(err.contains("hyphen"));
    }

    #[test]
    fn test_manifest_trailing_hyphen_rejected() {
        let mut manifest = make_manifest("my-agent");
        manifest.metadata.name = "agent-".to_string();
        let err = manifest.validate().unwrap_err();
        assert!(err.contains("hyphen"));
    }

    /// ITEM-65 (AEGIS ADR-044 clause 2, ADR-045 clause 3): the runtime's
    /// shape is checked by `AgentManifest::validate()`, so every deploy and
    /// update path refuses it with the RuntimeConfig sentence.
    #[test]
    fn test_manifest_invalid_runtime_shape_rejected() {
        let mut both = make_manifest("my-agent");
        both.spec.runtime.image = Some("ghcr.io/org/agent:v1".to_string());
        assert_eq!(
            both.validate().unwrap_err(),
            "spec.runtime: cannot specify both image and language+version (mutually exclusive)"
        );

        let mut unqualified = make_manifest("my-agent");
        unqualified.spec.runtime.language = None;
        unqualified.spec.runtime.version = None;
        unqualified.spec.runtime.image = Some("myimage:latest".to_string());
        let err = unqualified.validate().unwrap_err();
        assert!(
            err.starts_with("spec.runtime: image must be fully-qualified"),
            "{err}"
        );

        let mut neither = make_manifest("my-agent");
        neither.spec.runtime.language = None;
        neither.spec.runtime.version = None;
        let err = neither.validate().unwrap_err();
        assert!(
            err.starts_with("spec.runtime: must specify either"),
            "{err}"
        );

        let mut language_only = make_manifest("my-agent");
        language_only.spec.runtime.version = None;
        assert_eq!(
            language_only.validate().unwrap_err(),
            "spec.runtime: language requires version to be specified"
        );

        let mut custom = make_manifest("my-agent");
        custom.spec.runtime.language = None;
        custom.spec.runtime.version = None;
        custom.spec.runtime.image = Some("ghcr.io/org/agent:v1".to_string());
        assert!(custom.validate().is_ok(), "{:?}", custom.validate());
    }

    // ── ResourceLimits ────────────────────────────────────────────────────────

    #[test]
    fn test_resource_limits_parse_gibibytes() {
        assert_eq!(
            ResourceLimits::parse_size_to_bytes("1Gi"),
            Some(1024 * 1024 * 1024)
        );
        assert_eq!(
            ResourceLimits::parse_size_to_bytes("2Gi"),
            Some(2 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn test_resource_limits_parse_mebibytes() {
        assert_eq!(
            ResourceLimits::parse_size_to_bytes("512Mi"),
            Some(512 * 1024 * 1024)
        );
    }

    #[test]
    fn test_resource_limits_parse_kibibytes() {
        assert_eq!(ResourceLimits::parse_size_to_bytes("64Ki"), Some(64 * 1024));
    }

    #[test]
    fn test_resource_limits_parse_plain_bytes() {
        assert_eq!(ResourceLimits::parse_size_to_bytes("1024"), Some(1024));
    }

    #[test]
    fn test_resource_limits_parse_invalid() {
        assert_eq!(ResourceLimits::parse_size_to_bytes("invalid"), None);
    }

    #[test]
    fn test_resource_limits_memory_bytes() {
        let limits = ResourceLimits {
            cpu: 1000,
            memory: "256Mi".to_string(),
            disk: "1Gi".to_string(),
            timeout: None,
        };
        assert_eq!(limits.memory_bytes(), Some(256 * 1024 * 1024));
        assert_eq!(limits.disk_bytes(), Some(1024 * 1024 * 1024));
    }

    #[test]
    fn test_resource_limits_default() {
        let limits = ResourceLimits::default();
        assert_eq!(limits.cpu, 1000);
        assert_eq!(limits.memory, "512Mi");
        assert_eq!(limits.disk, "1Gi");
        assert!(limits.timeout.is_none());
    }

    #[test]
    fn test_tool_validation_parsing() {
        let yaml = r#"
apiVersion: aegis.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    model: smart
  volumes: []
  execution:
    mode: iterative
    max_iterations: 5
    tool_validation:
      - type: semantic
        judge_agent: "code-quality-judge"
        criteria: "Test criteria"
        min_score: 0.85
        timeout_seconds: 60
  security:
    filesystem:
      read: []
      write: []
    resources: {}
  tools: []
"#;
        let manifest: AgentManifest = serde_yaml::from_str(yaml).unwrap();
        let exec = manifest.spec.execution.unwrap();
        let tool_val = exec.tool_validation.unwrap();
        assert_eq!(tool_val.len(), 1);
        assert!(
            matches!(&tool_val[0], ValidatorSpec::Semantic { .. }),
            "Expected semantic validator"
        );
        if let ValidatorSpec::Semantic { judge_agent, .. } = &tool_val[0] {
            assert_eq!(judge_agent, "code-quality-judge");
        }
    }

    // ── Declared outputs (AEGIS ADR-005, Update of 2026-10-06, O1) ────────────

    /// `spec.execution.outputs` parses from a manifest, and `validate` refuses
    /// a path outside `/workspace` and an empty `magic`. Every clause is
    /// checked and reported, so one red names every broken one.
    #[test]
    fn declared_outputs_parse_and_validate_refuses_a_path_outside_workspace_and_an_empty_magic() {
        let mut complaints: Vec<String> = Vec::new();
        let strategy: ExecutionStrategy = serde_yaml::from_str(
            "outputs:\n  - path: /workspace/x.pdf\n    min_bytes: 1024\n    magic: \"%PDF\"\n",
        )
        .expect("spec.execution with outputs parses");
        let expected = vec![DeclaredOutput {
            path: "/workspace/x.pdf".to_string(),
            min_bytes: Some(1024),
            magic: Some("%PDF".to_string()),
        }];
        if strategy.outputs != expected {
            complaints.push(format!("parsed outputs were {:?}", strategy.outputs));
        }

        let with_outputs = |outputs: Vec<DeclaredOutput>| {
            let mut manifest = make_manifest("writer");
            manifest.spec.execution = Some(ExecutionStrategy {
                outputs,
                ..Default::default()
            });
            manifest.validate()
        };
        if let Err(e) = with_outputs(expected.clone()) {
            complaints.push(format!("a path under /workspace was refused: {e}"));
        }
        for outside in ["/etc/passwd", "/workspace", "/workspace/../etc/x", "x.pdf"] {
            match with_outputs(vec![DeclaredOutput {
                path: outside.to_string(),
                min_bytes: None,
                magic: None,
            }]) {
                Err(e) if e.contains("must be a file under /workspace") => {}
                other => complaints.push(format!(
                    "the path {outside} outside /workspace was not refused: {other:?}"
                )),
            }
        }
        match with_outputs(vec![DeclaredOutput {
            path: "/workspace/x.pdf".to_string(),
            min_bytes: None,
            magic: Some(String::new()),
        }]) {
            Err(e) if e.contains("has an empty magic") => {}
            other => complaints.push(format!("an empty magic was not refused: {other:?}")),
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
}
