// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use std::fmt;

/// What a tool asks of an API key ([`ApiScope::of_tool`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolScope {
    /// Every one of these scopes.
    Needs(&'static [ApiScope]),
    /// No key may call it, whatever it holds.
    NoKey,
    /// Nothing: its area is written in `LEFT_OUT`.
    LeftOut,
    /// Nothing says.
    Unmapped,
}

/// The areas whose tools ask a key for no scope, which its context and
/// profile govern. Most have scopes a person can already choose (aa
/// ITEM-418); asking for them comes with a later release. An entry ending in `*` is an area; any other
/// is one tool of an area that otherwise asks for scopes.
const LEFT_OUT: &[&str] = &[
    // Machines, and the states declared for hosts and providers.
    "aegis.edge.*",
    "aegis.host_state.*",
    "aegis.provider_state.*",
    "cmd.*",
    // Code and what is released from it.
    "aegis.git.*",
    "aegis.tree.*",
    "aegis.archive.*",
    "aegis.environment.*",
    "aegis.publish.*",
    // Workload identities, each change of which its approver answers.
    "aegis.identity.*",
    // Files.
    "aegis.file.*",
    "aegis.volume.*",
    "aegis.attachment.*",
    "fs.*",
    // Scripts.
    "aegis.script.*",
    // Connected apps, and the web.
    "mail.*",
    "calendar.*",
    "web.*",
    // What a caller reads to use the rest.
    "aegis.goal.status",
    "aegis.approval.status",
    "aegis.tools.*",
    "aegis.schema.*",
    "aegis.runtime.*",
    "aegis.system.*",
];

/// The reserved key of a run's input that carries the scopes of the API key
/// that starts it (aa ITEM-417), as `tenant_id` carries its tenant: written
/// at the dispatch boundary over anything the caller put there, and taken out
/// at the start, before the input is recorded. It only ever narrows a run.
pub const KEY_SCOPES_INPUT_KEY: &str = "aegis_key_scopes";

/// What a run that generates an agent, or a workflow with the agents it
/// needs, carries beside its key's scopes (AEGIS DEC-93 clause 8): leave for
/// its generator to store what it makes, as something new. No key holds a
/// mark, since none is a scope [`ApiScope::parse`] knows, and only the
/// orchestrator writes one, at the start.
pub const GENERATES_AGENT: &str = "run:generates-agent";
pub const GENERATES_WORKFLOW: &str = "run:generates-workflow";
/// The same leave on the run that judges and stores one generated workflow.
pub const STORES_GENERATED_WORKFLOW: &str = "run:stores-generated-workflow";

/// `held` with no mark: what a run hands to its children and to what it
/// starts.
pub fn without_marks(held: Option<Vec<String>>) -> Option<Vec<String>> {
    let marks = [
        GENERATES_AGENT,
        GENERATES_WORKFLOW,
        STORES_GENERATED_WORKFLOW,
    ];
    held.map(|held| {
        held.into_iter()
            .filter(|scope| !marks.contains(&scope.as_str()))
            .collect()
    })
}

/// `held` with `mark` and no other; no key's list stays none.
pub fn with_mark(held: Option<&[String]>, mark: &str) -> Option<Vec<String>> {
    without_marks(held.map(<[String]>::to_vec)).map(|mut held| {
        held.push(mark.to_string());
        held
    })
}

/// Of two lists of key scopes, what both hold. `None` is no key's list, which
/// narrows nothing.
pub fn narrower_scopes(
    one: Option<Vec<String>>,
    other: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (one, other) {
        (Some(one), Some(other)) => Some(
            one.into_iter()
                .filter(|scope| other.contains(scope))
                .collect(),
        ),
        (one, other) => one.or(other),
    }
}

/// Write `held` on a run's input over any list already there, or take that
/// list away when no key starts the run. An input that is no object cannot
/// carry them, and is refused for a key.
pub fn stamp_key_scopes(
    input: &mut serde_json::Value,
    held: Option<&[String]>,
) -> Result<(), String> {
    match (input.as_object_mut(), held) {
        (Some(map), Some(held)) => {
            map.insert(KEY_SCOPES_INPUT_KEY.to_string(), serde_json::json!(held));
        }
        (Some(map), None) => {
            map.remove(KEY_SCOPES_INPUT_KEY);
        }
        (None, Some(_)) => {
            return Err("a run an API key starts takes a JSON object as its input".to_string())
        }
        (None, None) => {}
    }
    Ok(())
}

/// Take the scopes [`stamp_key_scopes`] wrote out of a run's input. A value
/// that is not a list of names is a key that holds nothing.
pub fn take_key_scopes(input: &mut serde_json::Value) -> Option<Vec<String>> {
    input
        .as_object_mut()?
        .remove(KEY_SCOPES_INPUT_KEY)
        .map(|value| serde_json::from_value(value).unwrap_or_default())
}

/// Fine-grained resource:action scopes for API key authorization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ApiScope {
    // agent
    AgentDeploy,
    AgentRead,
    AgentList,
    AgentExecute,
    AgentGenerate,
    AgentLogs,
    AgentDelete,
    // workflow
    WorkflowDeploy,
    WorkflowRead,
    WorkflowList,
    WorkflowRun,
    WorkflowValidate,
    WorkflowGenerate,
    WorkflowLogs,
    WorkflowSignal,
    WorkflowCancel,
    WorkflowDelete,
    // execution
    ExecutionRead,
    ExecutionList,
    ExecutionStream,
    ExecutionLogs,
    ExecutionCancel,
    ExecutionRemove,
    // swarm
    SwarmRead,
    SwarmList,
    SwarmCancel,
    // secret
    SecretRead,
    SecretWrite,
    SecretList,
    SecretDelete,
    SecretRotate,
    // credential
    CredentialRead,
    CredentialList,
    CredentialCreate,
    CredentialDelete,
    CredentialRotate,
    CredentialGrant,
    // approval
    ApprovalRead,
    ApprovalList,
    ApprovalApprove,
    ApprovalReject,
    // tool approval (ADR-126): a user's own gated tool calls
    ToolApprovalRead,
    ToolApprovalDecide,
    // schedule (a person's own schedules)
    ScheduleRead,
    ScheduleWrite,
    // profile (a person's own profiles)
    ProfileRead,
    ProfileWrite,
    // stimulus
    StimulusIngest,
    // node
    NodeRead,
    NodeList,
    NodeRegister,
    NodeDeregister,
    NodeDrain,
    NodeShutdown,
    // stack
    StackRead,
    StackUp,
    StackDown,
    StackRestart,
    StackUpdate,
    StackUninstall,
    // key (API key self-management)
    KeyRead,
    KeyList,
    KeyCreate,
    KeyRevoke,
    // tenant
    TenantRead,
    TenantList,
    TenantOnboard,
    TenantProvision,
    // Chosen, and asked for by no tool yet (LEFT_OUT).
    // Machines: hosts, groups and commands on them
    MachineRead,
    MachineWrite,
    MachineRun,
    // The states declared for hosts and for providers
    HostStateRead,
    HostStateWrite,
    HostStateApply,
    ProviderStateRead,
    ProviderStateWrite,
    ProviderStateApply,
    // Files and volumes, and git
    FileRead,
    FileWrite,
    GitRead,
    GitWrite,
    // Scripts
    ScriptRead,
    ScriptWrite,
    ScriptRun,
    // Deploy environments, and publishing
    EnvironmentRead,
    EnvironmentWrite,
    PublishRead,
    PublishWrite,
    // Workload identities
    WorkloadIdentityRead,
    WorkloadIdentityWrite,
    // Connected services, such as mail and calendars
    ConnectionRead,
    ConnectionWrite,
}

impl ApiScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AgentDeploy => "agent:deploy",
            Self::AgentRead => "agent:read",
            Self::AgentList => "agent:list",
            Self::AgentExecute => "agent:execute",
            Self::AgentGenerate => "agent:generate",
            Self::AgentLogs => "agent:logs",
            Self::AgentDelete => "agent:delete",
            Self::WorkflowDeploy => "workflow:deploy",
            Self::WorkflowRead => "workflow:read",
            Self::WorkflowList => "workflow:list",
            Self::WorkflowRun => "workflow:run",
            Self::WorkflowValidate => "workflow:validate",
            Self::WorkflowGenerate => "workflow:generate",
            Self::WorkflowLogs => "workflow:logs",
            Self::WorkflowSignal => "workflow:signal",
            Self::WorkflowCancel => "workflow:cancel",
            Self::WorkflowDelete => "workflow:delete",
            Self::ExecutionRead => "execution:read",
            Self::ExecutionList => "execution:list",
            Self::ExecutionStream => "execution:stream",
            Self::ExecutionLogs => "execution:logs",
            Self::ExecutionCancel => "execution:cancel",
            Self::ExecutionRemove => "execution:remove",
            Self::SwarmRead => "swarm:read",
            Self::SwarmList => "swarm:list",
            Self::SwarmCancel => "swarm:cancel",
            Self::SecretRead => "secret:read",
            Self::SecretWrite => "secret:write",
            Self::SecretList => "secret:list",
            Self::SecretDelete => "secret:delete",
            Self::SecretRotate => "secret:rotate",
            Self::CredentialRead => "credential:read",
            Self::CredentialList => "credential:list",
            Self::CredentialCreate => "credential:create",
            Self::CredentialDelete => "credential:delete",
            Self::CredentialRotate => "credential:rotate",
            Self::CredentialGrant => "credential:grant",
            Self::ApprovalRead => "approval:read",
            Self::ApprovalList => "approval:list",
            Self::ApprovalApprove => "approval:approve",
            Self::ApprovalReject => "approval:reject",
            Self::ToolApprovalRead => "tool_approval:read",
            Self::ScheduleRead => "schedule:read",
            Self::ScheduleWrite => "schedule:write",
            Self::ProfileRead => "profile:read",
            Self::ProfileWrite => "profile:write",
            Self::ToolApprovalDecide => "tool_approval:decide",
            Self::StimulusIngest => "stimulus:ingest",
            Self::NodeRead => "node:read",
            Self::NodeList => "node:list",
            Self::NodeRegister => "node:register",
            Self::NodeDeregister => "node:deregister",
            Self::NodeDrain => "node:drain",
            Self::NodeShutdown => "node:shutdown",
            Self::StackRead => "stack:read",
            Self::StackUp => "stack:up",
            Self::StackDown => "stack:down",
            Self::StackRestart => "stack:restart",
            Self::StackUpdate => "stack:update",
            Self::StackUninstall => "stack:uninstall",
            Self::KeyRead => "key:read",
            Self::KeyList => "key:list",
            Self::KeyCreate => "key:create",
            Self::KeyRevoke => "key:revoke",
            Self::TenantRead => "tenant:read",
            Self::TenantList => "tenant:list",
            Self::TenantOnboard => "tenant:onboard",
            Self::TenantProvision => "tenant:provision",
            Self::MachineRead => "machine:read",
            Self::MachineWrite => "machine:write",
            Self::MachineRun => "machine:run",
            Self::HostStateRead => "host_state:read",
            Self::HostStateWrite => "host_state:write",
            Self::HostStateApply => "host_state:apply",
            Self::ProviderStateRead => "provider_state:read",
            Self::ProviderStateWrite => "provider_state:write",
            Self::ProviderStateApply => "provider_state:apply",
            Self::FileRead => "file:read",
            Self::FileWrite => "file:write",
            Self::GitRead => "git:read",
            Self::GitWrite => "git:write",
            Self::ScriptRead => "script:read",
            Self::ScriptWrite => "script:write",
            Self::ScriptRun => "script:run",
            Self::EnvironmentRead => "environment:read",
            Self::EnvironmentWrite => "environment:write",
            Self::PublishRead => "publish:read",
            Self::PublishWrite => "publish:write",
            Self::WorkloadIdentityRead => "workload_identity:read",
            Self::WorkloadIdentityWrite => "workload_identity:write",
            Self::ConnectionRead => "connection:read",
            Self::ConnectionWrite => "connection:write",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "agent:deploy" => Some(Self::AgentDeploy),
            "agent:read" => Some(Self::AgentRead),
            "agent:list" => Some(Self::AgentList),
            "agent:execute" => Some(Self::AgentExecute),
            "agent:generate" => Some(Self::AgentGenerate),
            "agent:logs" => Some(Self::AgentLogs),
            "agent:delete" => Some(Self::AgentDelete),
            "workflow:deploy" => Some(Self::WorkflowDeploy),
            "workflow:read" => Some(Self::WorkflowRead),
            "workflow:list" => Some(Self::WorkflowList),
            "workflow:run" => Some(Self::WorkflowRun),
            "workflow:validate" => Some(Self::WorkflowValidate),
            "workflow:generate" => Some(Self::WorkflowGenerate),
            "workflow:logs" => Some(Self::WorkflowLogs),
            "workflow:signal" => Some(Self::WorkflowSignal),
            "workflow:cancel" => Some(Self::WorkflowCancel),
            "workflow:delete" => Some(Self::WorkflowDelete),
            "execution:read" => Some(Self::ExecutionRead),
            "execution:list" => Some(Self::ExecutionList),
            "execution:stream" => Some(Self::ExecutionStream),
            "execution:logs" => Some(Self::ExecutionLogs),
            "execution:cancel" => Some(Self::ExecutionCancel),
            "execution:remove" => Some(Self::ExecutionRemove),
            "swarm:read" => Some(Self::SwarmRead),
            "swarm:list" => Some(Self::SwarmList),
            "swarm:cancel" => Some(Self::SwarmCancel),
            "secret:read" => Some(Self::SecretRead),
            "secret:write" => Some(Self::SecretWrite),
            "secret:list" => Some(Self::SecretList),
            "secret:delete" => Some(Self::SecretDelete),
            "secret:rotate" => Some(Self::SecretRotate),
            "credential:read" => Some(Self::CredentialRead),
            "credential:list" => Some(Self::CredentialList),
            "credential:create" => Some(Self::CredentialCreate),
            "credential:delete" => Some(Self::CredentialDelete),
            "credential:rotate" => Some(Self::CredentialRotate),
            "credential:grant" => Some(Self::CredentialGrant),
            "approval:read" => Some(Self::ApprovalRead),
            "approval:list" => Some(Self::ApprovalList),
            "approval:approve" => Some(Self::ApprovalApprove),
            "approval:reject" => Some(Self::ApprovalReject),
            "tool_approval:read" => Some(Self::ToolApprovalRead),
            "schedule:read" => Some(Self::ScheduleRead),
            "schedule:write" => Some(Self::ScheduleWrite),
            "profile:read" => Some(Self::ProfileRead),
            "profile:write" => Some(Self::ProfileWrite),
            "tool_approval:decide" => Some(Self::ToolApprovalDecide),
            "stimulus:ingest" => Some(Self::StimulusIngest),
            "node:read" => Some(Self::NodeRead),
            "node:list" => Some(Self::NodeList),
            "node:register" => Some(Self::NodeRegister),
            "node:deregister" => Some(Self::NodeDeregister),
            "node:drain" => Some(Self::NodeDrain),
            "node:shutdown" => Some(Self::NodeShutdown),
            "stack:read" => Some(Self::StackRead),
            "stack:up" => Some(Self::StackUp),
            "stack:down" => Some(Self::StackDown),
            "stack:restart" => Some(Self::StackRestart),
            "stack:update" => Some(Self::StackUpdate),
            "stack:uninstall" => Some(Self::StackUninstall),
            "key:read" => Some(Self::KeyRead),
            "key:list" => Some(Self::KeyList),
            "key:create" => Some(Self::KeyCreate),
            "key:revoke" => Some(Self::KeyRevoke),
            "tenant:read" => Some(Self::TenantRead),
            "tenant:list" => Some(Self::TenantList),
            "tenant:onboard" => Some(Self::TenantOnboard),
            "tenant:provision" => Some(Self::TenantProvision),
            "machine:read" => Some(Self::MachineRead),
            "machine:write" => Some(Self::MachineWrite),
            "machine:run" => Some(Self::MachineRun),
            "host_state:read" => Some(Self::HostStateRead),
            "host_state:write" => Some(Self::HostStateWrite),
            "host_state:apply" => Some(Self::HostStateApply),
            "provider_state:read" => Some(Self::ProviderStateRead),
            "provider_state:write" => Some(Self::ProviderStateWrite),
            "provider_state:apply" => Some(Self::ProviderStateApply),
            "file:read" => Some(Self::FileRead),
            "file:write" => Some(Self::FileWrite),
            "git:read" => Some(Self::GitRead),
            "git:write" => Some(Self::GitWrite),
            "script:read" => Some(Self::ScriptRead),
            "script:write" => Some(Self::ScriptWrite),
            "script:run" => Some(Self::ScriptRun),
            "environment:read" => Some(Self::EnvironmentRead),
            "environment:write" => Some(Self::EnvironmentWrite),
            "publish:read" => Some(Self::PublishRead),
            "publish:write" => Some(Self::PublishWrite),
            "workload_identity:read" => Some(Self::WorkloadIdentityRead),
            "workload_identity:write" => Some(Self::WorkloadIdentityWrite),
            "connection:read" => Some(Self::ConnectionRead),
            "connection:write" => Some(Self::ConnectionWrite),
            _ => None,
        }
    }

    /// What a call of `tool` asks of the API key that makes it (AEGIS DEC-93
    /// SD8, clause 7). Reads of a workflow's runs and of schedules ask what
    /// their REST routes ask. A schedule starts an agent or a workflow later,
    /// so what sets one going asks for the scopes of starting both besides
    /// its own; a goal's end stops both. What starts a run or spends on a
    /// provider asks for what starting an agent asks.
    pub fn of_tool(tool: &str) -> ToolScope {
        let needs: &'static [Self] = match tool {
            "aegis.agent.list" | "aegis.agent.search" => &[Self::AgentList],
            "aegis.agent.export" | "aegis.agent.versions" => &[Self::AgentRead],
            "aegis.agent.logs" => &[Self::AgentLogs],
            "aegis.agent.generate" => &[Self::AgentGenerate],
            "aegis.agent.create"
            | "aegis.agent.update"
            | "aegis.agent.promote"
            | "aegis.agent.demote" => &[Self::AgentDeploy],
            "aegis.agent.archive" | "aegis.agent.unarchive" => &[Self::AgentDelete],

            "aegis.workflow.list" | "aegis.workflow.search" | "aegis.workflow.executions.list" => {
                &[Self::WorkflowList]
            }
            "aegis.workflow.export"
            | "aegis.workflow.versions"
            | "aegis.workflow.status"
            | "aegis.workflow.wait"
            | "aegis.workflow.executions.get" => &[Self::WorkflowRead],
            "aegis.workflow.logs" => &[Self::WorkflowLogs],
            "aegis.workflow.validate" => &[Self::WorkflowValidate],
            "aegis.workflow.generate" => &[Self::WorkflowGenerate],
            "aegis.workflow.create"
            | "aegis.workflow.update"
            | "aegis.workflow.promote"
            | "aegis.workflow.demote" => &[Self::WorkflowDeploy],
            "aegis.workflow.run" => &[Self::WorkflowRun],
            "aegis.workflow.signal" => &[Self::WorkflowSignal],
            "aegis.workflow.cancel"
            | "aegis.workflow.executions.archive"
            | "aegis.workflow.executions.unarchive" => &[Self::WorkflowCancel],
            "aegis.workflow.archive" | "aegis.workflow.unarchive" | "aegis.workflow.remove" => {
                &[Self::WorkflowDelete]
            }

            "aegis.task.execute" | "aegis.execute.intent" => &[Self::AgentExecute],
            "aegis.agent.wait"
            | "aegis.task.status"
            | "aegis.task.wait"
            | "aegis.execute.status"
            | "aegis.execute.wait"
            | "aegis.execution.file" => &[Self::ExecutionRead],
            "aegis.task.list" => &[Self::ExecutionList],
            "aegis.task.logs" => &[Self::ExecutionLogs],
            "aegis.task.cancel" => &[Self::ExecutionCancel],
            "aegis.task.remove" | "aegis.task.archive" | "aegis.task.unarchive" => {
                &[Self::ExecutionRemove]
            }

            "aegis.schedule.list" | "aegis.schedule.get" | "aegis.schedule.runs" => {
                &[Self::ScheduleRead]
            }
            "aegis.schedule.pause" | "aegis.schedule.delete" => &[Self::ScheduleWrite],
            "aegis.schedule.create"
            | "aegis.schedule.update"
            | "aegis.schedule.resume"
            | "aegis.schedule.run_now" => {
                &[Self::ScheduleWrite, Self::AgentExecute, Self::WorkflowRun]
            }

            "aegis.goal.create"
            | "aegis.goal.evaluate"
            | "aegis.document.render"
            | "aegis.image.generate" => &[Self::AgentExecute],
            "aegis.goal.cancel" => &[Self::ExecutionCancel, Self::WorkflowCancel],

            "aegis.secret.list" => &[Self::SecretList],
            "aegis.secret.reveal" => &[Self::SecretRead],
            "aegis.secret.write" => &[Self::SecretWrite],
            "aegis.secret.delete" => &[Self::SecretDelete],

            // Answers a live enrollment token, and waits for no person.
            "aegis.edge.enrollment.issue" => return ToolScope::NoKey,

            _ if LEFT_OUT.iter().any(|area| match area.strip_suffix('*') {
                Some(prefix) => tool.starts_with(prefix),
                None => tool == *area,
            }) =>
            {
                return ToolScope::LeftOut
            }
            _ => return ToolScope::Unmapped,
        };
        ToolScope::Needs(needs)
    }

    /// Whether a key holding `held` may call `tool`, else the sentence its
    /// holder reads. A tool of ours that nothing maps is refused for every
    /// key; another server's tool is its connection's to govern.
    pub fn key_may_call(held: &[String], tool: &str) -> Result<(), String> {
        Self::holder_may_call("This API key", held, tool)
    }

    /// [`Self::key_may_call`] for a call a run makes, which carries the
    /// scopes `held` of the key that started it (aa ITEM-417).
    pub fn run_may_call(held: &[String], tool: &str) -> Result<(), String> {
        Self::holder_may_call("The API key that started this run", held, tool)
    }

    /// Whether what `tool` stores for a holder of `held` may only be new:
    /// not when no key bounds it or the key may call `tool`, and so when only
    /// one of `marks` lets it. Neither is the refusal.
    pub fn stores_only_new(
        held: Option<&[String]>,
        tool: &str,
        marks: &[&str],
    ) -> Result<bool, String> {
        let Some(held) = held else {
            return Ok(false);
        };
        match Self::run_may_call(held, tool) {
            Ok(()) => Ok(false),
            Err(_) if held.iter().any(|scope| marks.contains(&scope.as_str())) => Ok(true),
            Err(sentence) => Err(sentence),
        }
    }

    fn holder_may_call(holder: &str, held: &[String], tool: &str) -> Result<(), String> {
        let missing: Vec<&str> = match Self::of_tool(tool) {
            ToolScope::Needs(needs) => needs
                .iter()
                .map(Self::as_str)
                .filter(|needed| !held.iter().any(|scope| scope == needed))
                .collect(),
            ToolScope::NoKey => {
                return Err(format!(
                    "No API key may call {tool}. Sign in as yourself to use it."
                ))
            }
            ToolScope::Unmapped if tool.starts_with("aegis.") => {
                return Err(format!(
                    "{tool} has no API key scope yet, so no API key may call it."
                ))
            }
            ToolScope::LeftOut | ToolScope::Unmapped => Vec::new(),
        };
        if missing.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{holder} does not hold the scope {}, which {tool} needs. You can make a new key that holds it on the API keys page.",
            missing.join(" and "),
        ))
    }

    pub fn preset_readonly() -> Vec<Self> {
        vec![
            Self::AgentRead,
            Self::AgentList,
            Self::WorkflowRead,
            Self::WorkflowList,
            Self::ExecutionRead,
            Self::ExecutionList,
            Self::ExecutionLogs,
            Self::SwarmRead,
            Self::SwarmList,
            Self::NodeRead,
            Self::NodeList,
            Self::MachineRead,
            Self::HostStateRead,
            Self::ProviderStateRead,
            Self::FileRead,
            Self::GitRead,
            Self::ScriptRead,
            Self::EnvironmentRead,
            Self::PublishRead,
            Self::WorkloadIdentityRead,
            Self::ConnectionRead,
        ]
    }

    pub fn preset_execution() -> Vec<Self> {
        let mut scopes = Self::preset_readonly();
        scopes.extend([
            Self::AgentExecute,
            Self::AgentLogs,
            Self::WorkflowRun,
            Self::WorkflowLogs,
            Self::WorkflowSignal,
            Self::WorkflowCancel,
            Self::ExecutionStream,
            Self::ExecutionCancel,
            Self::SwarmCancel,
            Self::ApprovalRead,
            Self::ApprovalList,
            Self::ApprovalApprove,
            Self::ApprovalReject,
            Self::ToolApprovalRead,
            Self::ToolApprovalDecide,
            Self::ScheduleRead,
            Self::ScheduleWrite,
            Self::ProfileRead,
            Self::ProfileWrite,
            Self::FileWrite,
            Self::ScriptRun,
        ]);
        scopes
    }

    pub fn preset_developer() -> Vec<Self> {
        let mut scopes = Self::preset_execution();
        scopes.extend([
            Self::AgentDeploy,
            Self::AgentGenerate,
            Self::AgentDelete,
            Self::WorkflowDeploy,
            Self::WorkflowValidate,
            Self::WorkflowGenerate,
            Self::WorkflowDelete,
            Self::ExecutionRemove,
            Self::CredentialRead,
            Self::CredentialList,
            Self::CredentialCreate,
            Self::StimulusIngest,
            Self::KeyRead,
            Self::KeyList,
            Self::KeyCreate,
            Self::KeyRevoke,
            Self::GitWrite,
            Self::ScriptWrite,
            Self::EnvironmentWrite,
        ]);
        scopes
    }

    pub fn all() -> Vec<Self> {
        vec![
            Self::AgentDeploy,
            Self::AgentRead,
            Self::AgentList,
            Self::AgentExecute,
            Self::AgentGenerate,
            Self::AgentLogs,
            Self::AgentDelete,
            Self::WorkflowDeploy,
            Self::WorkflowRead,
            Self::WorkflowList,
            Self::WorkflowRun,
            Self::WorkflowValidate,
            Self::WorkflowGenerate,
            Self::WorkflowLogs,
            Self::WorkflowSignal,
            Self::WorkflowCancel,
            Self::WorkflowDelete,
            Self::ExecutionRead,
            Self::ExecutionList,
            Self::ExecutionStream,
            Self::ExecutionLogs,
            Self::ExecutionCancel,
            Self::ExecutionRemove,
            Self::SwarmRead,
            Self::SwarmList,
            Self::SwarmCancel,
            Self::SecretRead,
            Self::SecretWrite,
            Self::SecretList,
            Self::SecretDelete,
            Self::SecretRotate,
            Self::CredentialRead,
            Self::CredentialList,
            Self::CredentialCreate,
            Self::CredentialDelete,
            Self::CredentialRotate,
            Self::CredentialGrant,
            Self::ApprovalRead,
            Self::ApprovalList,
            Self::ApprovalApprove,
            Self::ApprovalReject,
            Self::ToolApprovalRead,
            Self::ToolApprovalDecide,
            Self::ScheduleRead,
            Self::ScheduleWrite,
            Self::ProfileRead,
            Self::ProfileWrite,
            Self::StimulusIngest,
            Self::NodeRead,
            Self::NodeList,
            Self::NodeRegister,
            Self::NodeDeregister,
            Self::NodeDrain,
            Self::NodeShutdown,
            Self::StackRead,
            Self::StackUp,
            Self::StackDown,
            Self::StackRestart,
            Self::StackUpdate,
            Self::StackUninstall,
            Self::KeyRead,
            Self::KeyList,
            Self::KeyCreate,
            Self::KeyRevoke,
            Self::TenantRead,
            Self::TenantList,
            Self::TenantOnboard,
            Self::TenantProvision,
            Self::MachineRead,
            Self::MachineWrite,
            Self::MachineRun,
            Self::HostStateRead,
            Self::HostStateWrite,
            Self::HostStateApply,
            Self::ProviderStateRead,
            Self::ProviderStateWrite,
            Self::ProviderStateApply,
            Self::FileRead,
            Self::FileWrite,
            Self::GitRead,
            Self::GitWrite,
            Self::ScriptRead,
            Self::ScriptWrite,
            Self::ScriptRun,
            Self::EnvironmentRead,
            Self::EnvironmentWrite,
            Self::PublishRead,
            Self::PublishWrite,
            Self::WorkloadIdentityRead,
            Self::WorkloadIdentityWrite,
            Self::ConnectionRead,
            Self::ConnectionWrite,
        ]
    }
}

impl fmt::Display for ApiScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiScope, ToolScope};

    fn held(preset: Vec<ApiScope>) -> Vec<String> {
        preset.iter().map(|s| s.as_str().to_string()).collect()
    }

    fn names(scopes: &[&str]) -> Vec<String> {
        scopes.iter().map(|s| s.to_string()).collect()
    }

    /// aa ITEM-417: of two lists the narrower is what both hold; an absent
    /// one is a person's and narrows nothing.
    #[test]
    fn the_narrower_of_two_lists_is_what_both_hold() {
        use super::narrower_scopes;
        let a = Some(names(&["agent:read", "agent:list"]));
        let b = Some(names(&["agent:list", "agent:deploy"]));
        assert_eq!(
            narrower_scopes(a.clone(), b),
            Some(names(&["agent:list"]))
        );
        assert_eq!(narrower_scopes(a.clone(), None), a);
        assert_eq!(narrower_scopes(None, a.clone()), a);
        assert_eq!(narrower_scopes(a, Some(Vec::new())), Some(Vec::new()));
        assert_eq!(narrower_scopes(None, None), None);
    }

    /// aa ITEM-417: an input that cannot carry a key's scopes is refused, so
    /// a run a key started is never recorded as a person's.
    #[test]
    fn an_input_that_cannot_carry_the_scopes_is_refused() {
        use super::{stamp_key_scopes, take_key_scopes};
        let held = names(&["agent:execute"]);
        let mut plain = serde_json::json!("do it");
        assert!(stamp_key_scopes(&mut plain, Some(&held)).is_err());
        assert!(stamp_key_scopes(&mut plain, None).is_ok());
        let mut object = serde_json::json!({ "task": "do it" });
        stamp_key_scopes(&mut object, Some(&held)).unwrap();
        assert_eq!(take_key_scopes(&mut object), Some(held));
        assert_eq!(object, serde_json::json!({ "task": "do it" }));
        assert_eq!(take_key_scopes(&mut object), None);
    }

    /// AEGIS DEC-93 clause 7: what each preset's key may and may not call.
    #[test]
    fn each_preset_holds_the_scopes_of_its_own_tools() {
        let readonly = held(ApiScope::preset_readonly());
        let execution = held(ApiScope::preset_execution());
        let developer = held(ApiScope::preset_developer());
        let all = held(ApiScope::all());
        // The tool, and whether a read-only, an execution and a developer
        // key may call it.
        for (tool, r, e, d) in [
            ("aegis.agent.list", true, true, true),
            ("aegis.agent.search", true, true, true),
            ("aegis.agent.versions", true, true, true),
            ("aegis.workflow.export", true, true, true),
            ("aegis.workflow.status", true, true, true),
            ("aegis.task.status", true, true, true),
            ("aegis.task.logs", true, true, true),
            ("aegis.agent.logs", false, true, true),
            ("aegis.workflow.logs", false, true, true),
            ("aegis.task.execute", false, true, true),
            ("aegis.execute.intent", false, true, true),
            ("aegis.workflow.run", false, true, true),
            ("aegis.workflow.signal", false, true, true),
            ("aegis.task.cancel", false, true, true),
            ("aegis.schedule.create", false, true, true),
            ("aegis.schedule.run_now", false, true, true),
            ("aegis.schedule.delete", false, true, true),
            ("aegis.schedule.list", false, true, true),
            ("aegis.goal.cancel", false, true, true),
            ("aegis.goal.create", false, true, true),
            ("aegis.goal.evaluate", false, true, true),
            ("aegis.document.render", false, true, true),
            ("aegis.image.generate", false, true, true),
            ("aegis.agent.create", false, false, true),
            ("aegis.agent.archive", false, false, true),
            ("aegis.workflow.update", false, false, true),
            ("aegis.workflow.generate", false, false, true),
            ("aegis.task.remove", false, false, true),
            ("aegis.task.archive", false, false, true),
            ("aegis.task.unarchive", false, false, true),
            ("aegis.workflow.executions.archive", false, true, true),
            ("aegis.workflow.executions.unarchive", false, true, true),
            ("aegis.secret.write", false, false, false),
            ("aegis.secret.list", false, false, false),
        ] {
            let may = |scopes: &[String]| ApiScope::key_may_call(scopes, tool).is_ok();
            assert_eq!(may(&readonly), r, "read-only: {tool}");
            assert_eq!(may(&execution), e, "execution: {tool}");
            assert_eq!(may(&developer), d, "developer: {tool}");
            assert!(may(&all), "every scope: {tool}");
            assert!(!may(&[]), "no scope: {tool}");
        }
    }

    /// Every tool this node registers asks for a scope or is in an area
    /// written down as left out: a new tool in neither fails here.
    #[test]
    fn every_registered_tool_asks_for_a_scope_or_is_knowingly_left_out() {
        use crate::infrastructure::tool_router::ToolRouter;
        let tools = ToolRouter::builtin_dispatchers();
        assert!(!tools.is_empty());
        let unmapped: Vec<String> = tools
            .into_iter()
            .map(|tool| tool.name)
            .filter(|name| ApiScope::of_tool(name) == ToolScope::Unmapped)
            .collect();
        assert!(unmapped.is_empty(), "{}", unmapped.join(", "));
    }

    /// The scopes of the areas nothing holds to one yet (aa ITEM-418) can be
    /// put on a key: each parses and is among every scope, a read-only key
    /// holds those that read and no other, and each preset holds the one
    /// below it.
    #[test]
    fn a_scope_of_an_area_left_out_can_be_chosen() {
        let (all, readonly) = (held(ApiScope::all()), held(ApiScope::preset_readonly()));
        let (execution, developer) = (
            held(ApiScope::preset_execution()),
            held(ApiScope::preset_developer()),
        );
        for scope in [
            "machine:read",
            "machine:write",
            "machine:run",
            "host_state:read",
            "host_state:write",
            "host_state:apply",
            "provider_state:read",
            "provider_state:write",
            "provider_state:apply",
            "file:read",
            "file:write",
            "git:read",
            "git:write",
            "script:read",
            "script:write",
            "script:run",
            "environment:read",
            "environment:write",
            "publish:read",
            "publish:write",
            "workload_identity:read",
            "workload_identity:write",
            "connection:read",
            "connection:write",
        ] {
            let parsed = ApiScope::parse(scope).unwrap_or_else(|| panic!("{scope} is no scope"));
            assert_eq!(parsed.as_str(), scope);
            assert!(all.iter().any(|s| s == scope), "{scope}");
            assert_eq!(
                readonly.iter().any(|s| s == scope),
                scope.ends_with(":read"),
                "read-only: {scope}"
            );
        }
        assert!(readonly.iter().all(|scope| execution.contains(scope)));
        assert!(execution.iter().all(|scope| developer.contains(scope)));
        for (scope, e, d) in [
            ("file:write", true, true),
            ("script:run", true, true),
            ("git:write", false, true),
            ("machine:run", false, false),
            ("host_state:apply", false, false),
            ("provider_state:apply", false, false),
            ("publish:write", false, false),
            ("workload_identity:write", false, false),
            ("connection:write", false, false),
        ] {
            assert_eq!(
                execution.iter().any(|s| s == scope),
                e,
                "execution: {scope}"
            );
            assert_eq!(
                developer.iter().any(|s| s == scope),
                d,
                "developer: {scope}"
            );
        }
    }

    /// Nothing requires them yet: every registered tool of an area left out
    /// answers a key that holds no scope at all.
    #[test]
    fn no_tool_of_an_area_left_out_is_refused_for_want_of_a_scope() {
        use crate::infrastructure::tool_router::ToolRouter;
        let mut seen = 0;
        for tool in ToolRouter::builtin_dispatchers() {
            if ApiScope::of_tool(&tool.name) != ToolScope::LeftOut {
                continue;
            }
            seen += 1;
            assert!(
                ApiScope::key_may_call(&[], &tool.name).is_ok(),
                "{}",
                tool.name
            );
        }
        assert!(seen > 0);
    }

    /// An area left out asks for nothing, and so does another server's tool;
    /// one of ours that nothing maps is refused for every key.
    #[test]
    fn a_tool_of_ours_that_nothing_maps_is_refused_for_a_key_holding_every_scope() {
        let all = held(ApiScope::all());
        for tool in [
            "aegis.goal.status",
            "aegis.approval.status",
            "web.fetch",
            "notes-1.lookup",
        ] {
            assert!(ApiScope::key_may_call(&[], tool).is_ok(), "{tool}");
        }
        for tool in [
            "aegis.workflow.not_yet_named",
            "aegis.execution.not_yet_named",
            "aegis.schedule.not_yet_named",
            "aegis.goal.not_yet_named",
            "aegis.not_yet_named.read",
        ] {
            assert!(ApiScope::key_may_call(&all, tool).is_err(), "{tool}");
        }
    }

    /// Exactly what a call asks for, where one scope is not enough or a
    /// neighbour's would be wrong: a key with all but one of them is refused.
    #[test]
    fn a_schedule_and_a_goals_end_ask_for_every_scope_they_use() {
        for (tool, needs) in [
            ("aegis.schedule.list", &["schedule:read"][..]),
            ("aegis.schedule.get", &["schedule:read"]),
            ("aegis.schedule.runs", &["schedule:read"]),
            ("aegis.schedule.pause", &["schedule:write"]),
            ("aegis.schedule.delete", &["schedule:write"]),
            (
                "aegis.schedule.create",
                &["schedule:write", "agent:execute", "workflow:run"],
            ),
            (
                "aegis.schedule.update",
                &["schedule:write", "agent:execute", "workflow:run"],
            ),
            (
                "aegis.schedule.resume",
                &["schedule:write", "agent:execute", "workflow:run"],
            ),
            (
                "aegis.schedule.run_now",
                &["schedule:write", "agent:execute", "workflow:run"],
            ),
            (
                "aegis.goal.cancel",
                &["execution:cancel", "workflow:cancel"],
            ),
            ("aegis.goal.create", &["agent:execute"]),
            ("aegis.goal.evaluate", &["agent:execute"]),
            ("aegis.document.render", &["agent:execute"]),
            ("aegis.image.generate", &["agent:execute"]),
        ] {
            let needed: Vec<String> = needs.iter().map(|s| s.to_string()).collect();
            assert!(ApiScope::key_may_call(&needed, tool).is_ok(), "{tool}");
            for left_out in needs {
                let without: Vec<String> = held(ApiScope::all())
                    .into_iter()
                    .filter(|scope| scope != left_out)
                    .collect();
                let said = ApiScope::key_may_call(&without, tool).unwrap_err();
                assert!(said.contains(left_out), "{tool}: {said}");
            }
        }
    }

    /// What answers a credential with no person's yes is for no key, and the
    /// refusal does not send its holder to make another.
    #[test]
    fn an_enrollment_token_is_issued_to_no_key() {
        let tool = "aegis.edge.enrollment.issue";
        let said = ApiScope::key_may_call(&held(ApiScope::all()), tool).unwrap_err();
        assert!(said.contains(tool), "{said}");
        assert!(!said.contains("make a new key"), "{said}");
        assert!(ApiScope::key_may_call(&[], "aegis.edge.fleet.list").is_ok());
    }

    /// The refusal names what is missing, only that, and the way on.
    #[test]
    fn a_refusal_names_the_missing_scope_and_that_a_new_key_can_hold_it() {
        let said = ApiScope::key_may_call(&["workflow:run".to_string()], "aegis.schedule.create")
            .unwrap_err();
        assert!(said.contains("agent:execute"), "{said}");
        assert!(!said.contains("workflow:run"), "{said}");
        assert!(said.contains("make a new key"), "{said}");
    }

    /// Every scope round-trips through its text, the two tool approval
    /// scopes (AEGIS ADR-126 D4) among them, and an execution key holds both.
    #[test]
    fn tool_approval_scopes_parse_and_are_granted_with_execution() {
        for scope in ApiScope::all() {
            assert_eq!(ApiScope::parse(scope.as_str()), Some(scope.clone()));
        }
        assert_eq!(
            ApiScope::parse("tool_approval:read"),
            Some(ApiScope::ToolApprovalRead)
        );
        assert_eq!(
            ApiScope::parse("tool_approval:decide"),
            Some(ApiScope::ToolApprovalDecide)
        );
        let execution = ApiScope::preset_execution();
        assert!(execution.contains(&ApiScope::ToolApprovalRead));
        assert!(execution.contains(&ApiScope::ToolApprovalDecide));
        assert!(!ApiScope::preset_readonly().contains(&ApiScope::ToolApprovalDecide));
    }

    /// The two schedule scopes (AEGIS ADR-139 N10) parse, are named in
    /// every scope's list, and an execution key holds both.
    #[test]
    fn schedule_scopes_parse_and_are_granted_with_execution() {
        let parsed = (
            ApiScope::parse("schedule:read"),
            ApiScope::parse("schedule:write"),
        );
        assert_eq!(
            parsed,
            (Some(ApiScope::ScheduleRead), Some(ApiScope::ScheduleWrite)),
            "the schedule scopes did not parse"
        );
        let all = ApiScope::all();
        let execution = ApiScope::preset_execution();
        for scope in [ApiScope::ScheduleRead, ApiScope::ScheduleWrite] {
            assert!(all.contains(&scope), "{scope} is not among every scope");
            assert!(
                execution.contains(&scope),
                "{scope} is not in an execution key"
            );
            assert_eq!(ApiScope::parse(scope.as_str()), Some(scope.clone()));
        }
    }

    /// The two profile scopes (AEGIS ADR-140 D3) parse, are named in every
    /// scope's list, and an execution key holds both.
    #[test]
    fn profile_scopes_parse_and_are_granted_with_execution() {
        let parsed = (
            ApiScope::parse("profile:read"),
            ApiScope::parse("profile:write"),
        );
        assert_eq!(
            parsed,
            (Some(ApiScope::ProfileRead), Some(ApiScope::ProfileWrite)),
            "the profile scopes did not parse"
        );
        let all = ApiScope::all();
        let execution = ApiScope::preset_execution();
        for scope in [ApiScope::ProfileRead, ApiScope::ProfileWrite] {
            assert!(all.contains(&scope), "{scope} is not among every scope");
            assert!(
                execution.contains(&scope),
                "{scope} is not in an execution key"
            );
            assert_eq!(ApiScope::parse(scope.as_str()), Some(scope.clone()));
        }
    }
}
