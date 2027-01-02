// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Harness children (AEGIS ADR-172 D1, D2)
//!
//! A harness child is an AEGIS execution of kind `harness`: a coding-agent
//! harness (`claude`, `grok`, `codex`, or another an operator names) run in a
//! container on this node through the container step machinery. Its record
//! ([`HarnessExecution`]) names its parent, the person at the root of its
//! tree, its profile, its task, its working volume, its state and its usage.
//! Nothing here needs Carbon.
//!
//! A [`HarnessProfile`] says what a harness needs: its image, its command and
//! how the task reaches it, the hosts and model APIs it calls, where it reads
//! its MCP configuration and how its token usage is read. Profiles for Claude
//! Code, Grok and Codex are built in; a node's `spec.harness.profiles` adds
//! others and replaces a built-in by its name.
//!
//! A key never enters the container (D3). A profile names each model API it
//! calls and where that API's key is kept; the network layer adds the key to
//! each request. A profile whose key has no such place is refused at spawn,
//! naming the host.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::model_api::{model_api, ModelApi, MODEL_APIS};
use crate::domain::network_policy::{EgressRule, EgressRuleSpec, NetworkPolicy, Protocol};
use crate::domain::repository::RepositoryError;
use crate::domain::runtime::{ContainerResources, RunEndpoint};
use crate::domain::shared_kernel::{TenantId, VolumeId};

/// The kind of execution a harness child is.
pub const HARNESS_KIND: &str = "harness";

/// The token of a profile's command the task, or its file's path, replaces.
pub const TASK_TOKEN: &str = "{task}";

/// How long a harness runs when its profile sets no timeout.
pub const DEFAULT_HARNESS_TIMEOUT: Duration = Duration::from_secs(60 * 60);

// ─── The record (D1) ────────────────────────────────────────────────────────

/// A harness child's execution id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HarnessExecutionId(pub Uuid);

impl HarnessExecutionId {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl fmt::Display for HarnessExecutionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Who started a harness child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HarnessParent {
    /// A person, by their subject.
    Person { sub: String },
    /// An agent execution.
    Execution { id: Uuid },
    /// A state of a workflow run.
    WorkflowExecution { id: Uuid, state: String },
    /// Another harness child.
    Harness { id: HarnessExecutionId },
}

impl fmt::Display for HarnessParent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Person { sub } => write!(f, "person {sub}"),
            Self::Execution { id } => write!(f, "execution {id}"),
            Self::WorkflowExecution { id, state } => {
                write!(f, "state {state} of workflow execution {id}")
            }
            Self::Harness { id } => write!(f, "harness child {id}"),
        }
    }
}

/// Where a harness child is in its life. It ends once and never runs again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessState {
    Running,
    /// The harness exited 0.
    Succeeded,
    /// The harness exited otherwise, or could not be run to its end.
    Failed,
}

impl HarnessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::Running, Self::Succeeded, Self::Failed]
            .into_iter()
            .find(|state| state.as_str() == text)
    }
}

/// Who says how many tokens a harness child used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The harness itself: as true as the harness reports it (D8).
    Harness,
}

/// Model tokens a harness child used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedTokens {
    /// Every input token, those read from a cache among them.
    pub input: u64,
    /// The input tokens read from a cache.
    pub cached_input: u64,
    pub output: u64,
    pub reported_by: UsageSource,
}

/// What a harness child used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HarnessUsage {
    /// The container's wall-clock time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<ReportedTokens>,
}

/// How a harness child ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessOutcome {
    pub state: HarnessState,
    pub exit_code: Option<i32>,
    /// Why it failed, in a sentence.
    pub error: Option<String>,
    pub usage: HarnessUsage,
    pub ended_at: DateTime<Utc>,
}

impl HarnessOutcome {
    /// It could not be run to its end, for `why`.
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            state: HarnessState::Failed,
            exit_code: None,
            error: Some(why.into()),
            usage: HarnessUsage::default(),
            ended_at: Utc::now(),
        }
    }

    /// The harness exited with `exit_code`.
    pub fn exited(exit_code: i32, usage: HarnessUsage) -> Self {
        let succeeded = exit_code == 0;
        Self {
            state: if succeeded {
                HarnessState::Succeeded
            } else {
                HarnessState::Failed
            },
            exit_code: Some(exit_code),
            error: (!succeeded).then(|| format!("the harness exited with code {exit_code}")),
            usage,
            ended_at: Utc::now(),
        }
    }
}

/// A harness child's record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessExecution {
    pub id: HarnessExecutionId,
    pub tenant_id: TenantId,
    pub parent: HarnessParent,
    /// The person at the root of its tree; `None` when no person is.
    pub root_person: Option<String>,
    /// The workflow run at the root of its tree, when one is: what that run
    /// may read of its workspace's secrets, the child may.
    pub root_run: Option<Uuid>,
    /// The security context at the root of its tree, which bounds its
    /// network. AEGIS derives it; a spawn never names one (D4).
    pub security_context_name: String,
    /// Its profile, as it was when the child was spawned.
    pub profile: HarnessProfile,
    /// The image its profile resolved to.
    pub image: String,
    pub task: String,
    pub working_volume_id: VolumeId,
    /// The node that runs it.
    pub node_id: String,
    /// Its place on its run network, once it has one: what the node binds
    /// again when it finds the child still running after a restart.
    pub endpoint: Option<RunEndpoint>,
    pub state: HarnessState,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub usage: HarnessUsage,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

impl HarnessExecution {
    pub fn kind(&self) -> &'static str {
        HARNESS_KIND
    }

    /// End it with `outcome`. False when it had already ended: the first end
    /// stands.
    pub fn end(&mut self, outcome: &HarnessOutcome) -> bool {
        if self.state != HarnessState::Running {
            return false;
        }
        self.state = outcome.state;
        self.exit_code = outcome.exit_code;
        self.error = outcome.error.clone();
        self.usage = outcome.usage;
        self.ended_at = Some(outcome.ended_at);
        true
    }
}

/// The harness children of a deployment.
#[async_trait]
pub trait HarnessRepository: Send + Sync {
    async fn insert(&self, harness: &HarnessExecution) -> Result<(), RepositoryError>;

    async fn find(
        &self,
        tenant_id: &TenantId,
        id: HarnessExecutionId,
    ) -> Result<Option<HarnessExecution>, RepositoryError>;

    /// Record its place on its run network.
    async fn set_endpoint(
        &self,
        id: HarnessExecutionId,
        endpoint: &RunEndpoint,
    ) -> Result<(), RepositoryError>;

    /// End a running child. False when it had already ended.
    async fn end(
        &self,
        id: HarnessExecutionId,
        outcome: &HarnessOutcome,
    ) -> Result<bool, RepositoryError>;

    /// The children `node_id` runs, oldest first.
    async fn running_on(&self, node_id: &str) -> Result<Vec<HarnessExecution>, RepositoryError>;
}

// ─── The profile (D2) ───────────────────────────────────────────────────────

/// A standard runtime, as a profile names one for its image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessRuntime {
    pub language: String,
    pub version: String,
}

/// How the task reaches the harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "via", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskDelivery {
    /// On the harness's standard input.
    Stdin,
    /// As the argument `{task}` of the command.
    Argument,
    /// In a file at `path`, which replaces `{task}` in the command.
    File { path: String },
}

/// A model API the harness calls. The network layer ends its host's TLS and
/// adds the key to each request; the harness never holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessModelApi {
    /// The name of one of the built-in model APIs, e.g. `anthropic`.
    pub api: String,
    /// Where its key is kept in the workspace's secrets, as `PATH#FIELD`.
    /// None takes the node's own `spec.harness.model_keys` entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl HarnessModelApi {
    fn api(&self) -> Result<&'static ModelApi, String> {
        known_model_api(&self.api)
    }
}

fn known_model_api(name: &str) -> Result<&'static ModelApi, String> {
    model_api(name).ok_or_else(|| {
        let names: Vec<&str> = MODEL_APIS.iter().map(|api| api.name).collect();
        format!("{name} is not one of the model APIs: {}", names.join(", "))
    })
}

/// Where the harness reads its MCP configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessMcpConfig {
    /// The file, in the container.
    pub path: String,
    /// Arguments the command needs to read it, added only when it is written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// How a harness's token usage is read from what it prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageReader {
    /// Claude Code's `--output-format json` result.
    ClaudeJson,
    /// Codex's `exec --json` events, one a line.
    CodexJsonl,
    /// The harness reports none that AEGIS reads.
    #[default]
    None,
}

impl UsageReader {
    /// The tokens `stdout` reports, or `None` when it reports none.
    pub fn read(self, stdout: &str) -> Option<ReportedTokens> {
        let field = |usage: &serde_json::Value, name: &str| usage[name].as_u64().unwrap_or(0);
        let lines = || {
            stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        };
        match self {
            Self::None => None,
            Self::ClaudeJson => {
                let result = lines().rfind(|v| v["type"] == "result")?;
                let usage = result.get("usage")?;
                let cached = field(usage, "cache_read_input_tokens");
                Some(ReportedTokens {
                    // Claude Code counts cached input apart from the rest.
                    input: field(usage, "input_tokens")
                        + field(usage, "cache_creation_input_tokens")
                        + cached,
                    cached_input: cached,
                    output: field(usage, "output_tokens"),
                    reported_by: UsageSource::Harness,
                })
            }
            Self::CodexJsonl => lines()
                .filter(|v| v["type"] == "turn.completed")
                .filter_map(|v| v.get("usage").cloned())
                .fold(None, |total: Option<ReportedTokens>, usage| {
                    let before = total.unwrap_or(ReportedTokens {
                        input: 0,
                        cached_input: 0,
                        output: 0,
                        reported_by: UsageSource::Harness,
                    });
                    Some(ReportedTokens {
                        input: before.input + field(&usage, "input_tokens"),
                        cached_input: before.cached_input + field(&usage, "cached_input_tokens"),
                        output: before.output + field(&usage, "output_tokens"),
                        reported_by: UsageSource::Harness,
                    })
                }),
        }
    }
}

fn default_run_as_user() -> String {
    "1000:1000".to_string()
}

fn default_workdir() -> String {
    "/workspace".to_string()
}

fn default_volume_size_mb() -> u64 {
    10 * 1024
}

/// What a harness needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessProfile {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// A custom runtime's image. Exactly one of `image` and
    /// `runtime` is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// A standard runtime, whose image the node's registry names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<HarnessRuntime>,
    pub command: Vec<String>,
    pub task: TaskDelivery,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The hosts the harness calls, its model APIs apart. A host that needs
    /// a key and is no built-in model API is a `tls: terminate` rule with an
    /// `inject`.
    #[serde(default)]
    pub network: NetworkPolicy,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_apis: Vec<HarnessModelApi>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_config: Option<HarnessMcpConfig>,
    #[serde(default)]
    pub usage: UsageReader,
    #[serde(default = "default_run_as_user")]
    pub run_as_user: String,
    /// Where the working volume is mounted, and where the harness starts.
    #[serde(default = "default_workdir")]
    pub workdir: String,
    /// The size of the working volume.
    #[serde(default = "default_volume_size_mb")]
    pub volume_size_mb: u64,
    /// CPU, memory and timeout; [`DEFAULT_HARNESS_TIMEOUT`] with no timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ContainerResources>,
}

impl HarnessProfile {
    /// Refuse a profile no spawn could use.
    pub fn validate(&self) -> Result<(), String> {
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 64
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
        if !name_ok {
            return Err(format!(
                "harness profile {:?}: a name is 1 to 64 lower-case letters, digits, '-' or '_'",
                self.name
            ));
        }
        let refused = |why: String| Err(format!("harness profile {}: {why}", self.name));
        if self.image.is_some() == self.runtime.is_some() {
            return refused("name exactly one of image and runtime".to_string());
        }
        if self.command.is_empty() {
            return refused("its command is empty".to_string());
        }
        let tokens = self.command.iter().filter(|a| *a == TASK_TOKEN).count();
        match (&self.task, tokens) {
            (TaskDelivery::Stdin, 0) | (TaskDelivery::Argument | TaskDelivery::File { .. }, 1) => {}
            (TaskDelivery::Stdin, _) => {
                return refused(format!(
                    "the task is given on standard input, so its command names no {TASK_TOKEN}"
                ));
            }
            _ => {
                return refused(format!(
                    "its command names {TASK_TOKEN} once, as an argument of its own"
                ));
            }
        }
        let mut paths = vec![("workdir", self.workdir.as_str())];
        if let TaskDelivery::File { path } = &self.task {
            paths.push(("task.path", path));
        }
        if let Some(mcp) = &self.mcp_config {
            paths.push(("mcp_config.path", &mcp.path));
        }
        for (field, path) in paths {
            if !path.starts_with('/') || path.split('/').any(|s| s == "..") {
                return refused(format!("{field} {path:?} is not an absolute path"));
            }
        }
        if self.volume_size_mb == 0 {
            return refused("volume_size_mb is 0".to_string());
        }
        if let Some(key) = self
            .env
            .iter()
            .find(|(_, value)| value.contains("((secret."))
            .map(|(key, _)| key)
        {
            return refused(format!(
                "env {key} names a secret; a key is never passed in the environment, only added to requests by the network layer"
            ));
        }
        for called in &self.model_apis {
            let checked = called.api().and_then(|api| match &called.secret {
                Some(secret) => api.rule(Some(secret)).map(|_| ()),
                None => Ok(()),
            });
            checked.or_else(refused)?;
        }
        Ok(())
    }

    /// Everything the harness may reach: its hosts, and its model APIs with
    /// their keys added at the network layer. Refused, naming the host, when
    /// a model API's key has no place it is kept in (D3).
    pub fn network_policy(&self) -> Result<NetworkPolicy, String> {
        let mut policy = self.network.clone();
        for called in &self.model_apis {
            let rule = called
                .api()
                .and_then(|api| api.rule(called.secret.as_deref()))
                .map_err(|why| format!("harness profile {}: {why}", self.name))?;
            policy.egress.push(rule);
        }
        Ok(policy)
    }

    /// The command that gives the harness `task`.
    pub fn command_for(&self, task: &str) -> Vec<String> {
        let given = match &self.task {
            TaskDelivery::Stdin => None,
            TaskDelivery::Argument => Some(task),
            TaskDelivery::File { path } => Some(path.as_str()),
        };
        self.command
            .iter()
            .map(|argument| match given {
                Some(given) if argument == TASK_TOKEN => given.to_string(),
                _ => argument.clone(),
            })
            .collect()
    }

    /// How long a child of this profile may run.
    pub fn timeout(&self) -> Duration {
        self.resources
            .as_ref()
            .and_then(|r| r.timeout)
            .unwrap_or(DEFAULT_HARNESS_TIMEOUT)
    }
}

/// `spec.harness`: this node's harness children.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    /// Profiles added to the built-in ones; one with a built-in's name
    /// replaces it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<HarnessProfile>,
    /// Where each model API's key is kept in a workspace's secrets, as
    /// `PATH#FIELD` by the API's name, for a profile that does not say.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_keys: BTreeMap<String, String>,
}

impl HarnessConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        HarnessProfiles::with_operator(Some(self))
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("spec.harness: {e}"))
    }
}

/// The profiles a node spawns from, by name.
#[derive(Debug, Clone)]
pub struct HarnessProfiles {
    profiles: BTreeMap<String, HarnessProfile>,
}

impl HarnessProfiles {
    /// Claude Code, Grok and Codex.
    pub fn built_in() -> Self {
        Self {
            profiles: [claude_code(), grok(), codex()]
                .into_iter()
                .map(|profile| (profile.name.clone(), profile))
                .collect(),
        }
    }

    /// The built-in profiles with `operator`'s added, each model API's key
    /// where `operator` keeps it.
    pub fn with_operator(operator: Option<&HarnessConfig>) -> Result<Self, String> {
        let mut all = Self::built_in();
        let mut named = HashSet::new();
        for profile in operator.into_iter().flat_map(|config| &config.profiles) {
            profile.validate()?;
            if !named.insert(profile.name.as_str()) {
                return Err(format!("harness profile {} is given twice", profile.name));
            }
            all.profiles.insert(profile.name.clone(), profile.clone());
        }
        for (name, secret) in operator.into_iter().flat_map(|config| &config.model_keys) {
            let api = known_model_api(name).map_err(|why| format!("model_keys: {why}"))?;
            api.rule(Some(secret))
                .map_err(|why| format!("model_keys: {why}"))?;
            for called in all.profiles.values_mut().flat_map(|p| &mut p.model_apis) {
                if called.api == *name {
                    called.secret.get_or_insert_with(|| secret.clone());
                }
            }
        }
        Ok(all)
    }

    /// The profile `name`, or a sentence naming those there are.
    pub fn get(&self, name: &str) -> Result<&HarnessProfile, String> {
        self.profiles.get(name).ok_or_else(|| {
            format!(
                "harness profile {name} is not one of this node's profiles: {}",
                self.names().join(", ")
            )
        })
    }

    pub fn names(&self) -> Vec<&str> {
        self.profiles.keys().map(String::as_str).collect()
    }
}

/// The one host of a built-in profile's own: the registry its package is
/// fetched from at run time.
fn package_registry() -> NetworkPolicy {
    let rule = EgressRule::try_from(EgressRuleSpec {
        host: Some("registry.npmjs.org".to_string()),
        ports: vec![443],
        protocol: Some(Protocol::Tls),
        ..Default::default()
    })
    .expect("a built-in profile's rule is valid");
    NetworkPolicy {
        egress: vec![rule],
        peers: Vec::new(),
    }
}

/// A built-in profile: a package run by `npx` on the standard Node runtime,
/// calling the model API `api`.
fn built_in_profile(name: &str, description: &str, api: &str, command: &[&str]) -> HarnessProfile {
    HarnessProfile {
        name: name.to_string(),
        description: description.to_string(),
        image: None,
        runtime: Some(HarnessRuntime {
            language: "javascript".to_string(),
            version: "20".to_string(),
        }),
        command: command.iter().map(|a| a.to_string()).collect(),
        task: TaskDelivery::Stdin,
        env: BTreeMap::from([("HOME".to_string(), "/home/node".to_string())]),
        network: package_registry(),
        model_apis: vec![HarnessModelApi {
            api: api.to_string(),
            secret: None,
        }],
        mcp_config: None,
        usage: UsageReader::None,
        run_as_user: default_run_as_user(),
        workdir: default_workdir(),
        volume_size_mb: default_volume_size_mb(),
        resources: Some(ContainerResources {
            cpu: Some(2000),
            memory: Some("4Gi".to_string()),
            timeout: Some(DEFAULT_HARNESS_TIMEOUT),
        }),
    }
}

fn claude_code() -> HarnessProfile {
    HarnessProfile {
        mcp_config: Some(HarnessMcpConfig {
            path: "/run/aegis/mcp.json".to_string(),
            args: vec![
                "--mcp-config".to_string(),
                "/run/aegis/mcp.json".to_string(),
            ],
        }),
        usage: UsageReader::ClaudeJson,
        ..built_in_profile(
            "claude-code",
            "Claude Code, Anthropic's coding agent",
            "anthropic",
            &[
                "npx",
                "--yes",
                "@anthropic-ai/claude-code@2.1.357",
                "-p",
                "--output-format",
                "json",
                "--dangerously-skip-permissions",
            ],
        )
    }
}

fn codex() -> HarnessProfile {
    HarnessProfile {
        mcp_config: Some(HarnessMcpConfig {
            path: "/home/node/.codex/config.toml".to_string(),
            args: Vec::new(),
        }),
        usage: UsageReader::CodexJsonl,
        ..built_in_profile(
            "codex",
            "Codex, OpenAI's coding agent",
            "openai",
            &[
                "npx",
                "--yes",
                "@openai/codex@0.180.0",
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--dangerously-bypass-approvals-and-sandbox",
                "-",
            ],
        )
    }
}

/// Grok unpacks its binary in its package's install script, and install
/// scripts run only in an image build, never at a spawn. Until its image is
/// baked (zaru ITEM-925) this command fetches the package without it.
fn grok() -> HarnessProfile {
    HarnessProfile {
        task: TaskDelivery::File {
            path: "/run/aegis/task.md".to_string(),
        },
        ..built_in_profile(
            "grok",
            "Grok, xAI's coding agent",
            "xai",
            &[
                "npx",
                "--yes",
                "--ignore-scripts",
                "@xai-official/grok@1.0.116",
                "-p",
                "--prompt-file",
                TASK_TOKEN,
                "--output-format",
                "json",
                "--max-turns",
                "50",
                "--always-approve",
            ],
        )
    }
}
