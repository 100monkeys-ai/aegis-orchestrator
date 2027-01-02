// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Domain Repository Interfaces (AGENTS.md §Repository Patterns)
//!
//! Persistence contracts for each aggregate root, following the DDD Repository
//! pattern: one repository per aggregate, interface defined in the domain layer,
//! implemented in `crate::infrastructure::repositories`.
//!
//! | Trait | Aggregate | Implementations |
//! |-------|-----------|----------------|
//! | `AgentRepository` | `Agent` | `InMemoryAgentRepository`, `PostgresAgentRepository` |
//! | `ExecutionRepository` | `Execution` | `InMemoryExecutionRepository` |
//! | `WorkflowRepository` | `Workflow` | `InMemoryWorkflowRepository` |
//! | `VolumeRepository` | `Volume` | `InMemoryVolumeRepository`, `PostgresVolumeRepository` |
//!
//! ## Storage Backend Abstraction
//!
//! Concrete implementations are selected at orchestrator startup based on
//! configuration (`aegis-config.yaml`). In-memory implementations are used
//! for development and testing; PostgreSQL implementations (ADR-025) for
//! production.
//!
//! See AGENTS.md §Repository Patterns, ADR-025 (PostgreSQL Schema).
//!
//! # Code Quality Principles
//!
//! - Keep repository contracts in the domain layer and implementations in infrastructure.
//! - Return explicit errors for missing or inconsistent persistence state.
//! - Preserve aggregate boundaries and tenant scoping in repository methods.

// Repository Pattern - Storage Backend Abstraction
//
// Defines pluggable storage backend for repositories, enabling:
// - In-memory storage for development/testing
// - PostgreSQL for production persistence
// - Future storage backends (SQLite, etc.)
//
// Follows DDD Repository Pattern from AGENTS.md

use crate::domain::agent::{Agent, AgentId, AgentScope, AgentStatus};
use crate::domain::execution::{Execution, ExecutionId};
use crate::domain::tenancy::Tenant;
use crate::domain::tenant::TenantId;
use crate::domain::volume::{Volume, VolumeId, VolumeOwnership};
use crate::domain::workflow::{Workflow, WorkflowId, WorkflowScope, WorkflowStatus};
use async_trait::async_trait;

/// Storage backend enum for pluggable persistence
#[derive(Debug, Clone)]
pub enum StorageBackend {
    InMemory,
    PostgreSQL(PostgresConfig),
    // Future: SQLite(SqliteConfig),
}

#[derive(Debug, Clone)]
pub struct PostgresConfig {
    /// A connection URL, which may carry the password; prints redacted.
    pub connection_string: crate::domain::secrets::SensitiveUrl,
}

// ============================================================================
// Active and archived rows (AEGIS ADR-148)
// ============================================================================

/// Which rows a list reads by status (AEGIS ADR-148): the live lists
/// read `Active` unless `?status=archived|all` asks for the others. For an
/// agent, `Active` is every row not archived, so a paused agent stays listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    Active,
    Archived,
    All,
}

/// The sentence a `?status` of another word is refused with.
pub const STATUS_FILTER_REFUSAL: &str = "status must be one of: active, archived, all";

impl StatusFilter {
    /// The text a repository binds for the filter: `active`, `archived`
    /// or `all`.
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Archived => "archived",
            Self::All => "all",
        }
    }

    /// `?status`: `active` when absent, else `active`, `archived` or `all`.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim) {
            None | Some("") | Some("active") => Ok(Self::Active),
            Some("archived") => Ok(Self::Archived),
            Some("all") => Ok(Self::All),
            Some(_) => Err(STATUS_FILTER_REFUSAL.to_string()),
        }
    }

    /// Whether a workflow of `status` is read.
    pub fn admits_workflow(self, status: WorkflowStatus) -> bool {
        match self {
            Self::Active => status == WorkflowStatus::Active,
            Self::Archived => status == WorkflowStatus::Archived,
            Self::All => true,
        }
    }

    /// Whether an agent of `status` is read.
    pub fn admits_agent(self, status: &AgentStatus) -> bool {
        match self {
            Self::Active => *status != AgentStatus::Archived,
            Self::Archived => *status == AgentStatus::Archived,
            Self::All => true,
        }
    }
}

/// The set of workflows a list reads, before its status filter.
#[derive(Debug, Clone, Copy)]
pub enum WorkflowListing<'a> {
    /// Every tenant's (operator only, ADR-097).
    All,
    /// The global (built-in) rows.
    Global,
    /// A tenant's own rows and the global rows.
    Visible(&'a TenantId),
    /// A tenant's own rows.
    Tenant(&'a TenantId),
}

/// The set of agents a list reads, before its status filter.
#[derive(Debug, Clone, Copy)]
pub enum AgentListing<'a> {
    /// Every tenant's (operator only, ADR-097).
    All,
    /// A tenant's own rows and the global rows.
    Visible(&'a TenantId),
    /// A tenant's own rows.
    Tenant(&'a TenantId),
}

/// The sentence a caller asking to set a built-in's status is refused with.
pub const BUILTIN_STATUS_REFUSAL: &str = "a built-in's status is set by its deploy";

/// What a status change asked for by id, or by name and version, did.
#[derive(Debug, Clone)]
pub enum StatusChange<T> {
    /// The row now has the status asked for.
    Changed(T),
    /// No row of the caller's tenant has that id or name (and version).
    NotFound,
    /// The row is a built-in: its status is set by its deploy (403).
    Global,
    /// The name has several rows and no version was named (409).
    Ambiguous { name: String, versions: usize },
}

impl<T> StatusChange<T> {
    /// The refusal's sentence for `Ambiguous`.
    pub fn ambiguous_sentence(name: &str, versions: usize) -> String {
        format!("'{name}' has {versions} versions; name the version")
    }
}

/// A new run or schedule naming an archived row by its id, or by name and
/// version, is refused with the name's active version (A10). A schedule that
/// names an archived id fails its next run with this refusal and is never
/// retargeted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{kind} '{name}' version '{version}' is archived; {}", active_clause(name, active_version.as_deref()))]
pub struct ArchivedTarget {
    /// `workflow` or `agent`.
    pub kind: &'static str,
    pub name: String,
    pub version: String,
    /// The version of the name a run resolves to now, if any is active.
    pub active_version: Option<String>,
}

fn active_clause(name: &str, active_version: Option<&str>) -> String {
    match active_version {
        Some(version) => format!("the active version is '{version}'"),
        None => format!("no version of '{name}' is active"),
    }
}

impl ArchivedTarget {
    /// The refusal of a run of the archived `workflow`.
    pub fn workflow(workflow: &Workflow, active_version: Option<String>) -> Self {
        Self {
            kind: "workflow",
            name: workflow.metadata.name.clone(),
            version: workflow.metadata.version.clone().unwrap_or_default(),
            active_version,
        }
    }

    /// The refusal of a run of the archived `agent`.
    pub fn agent(agent: &Agent, active_version: Option<String>) -> Self {
        Self {
            kind: "agent",
            name: agent.name.clone(),
            version: agent.manifest.metadata.version.clone(),
            active_version,
        }
    }
}

/// A snapshot of a specific agent version from the append-only version history.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentVersion {
    pub id: uuid::Uuid,
    pub version: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub manifest_yaml: String,
}

/// Repository interface for Agent aggregates
/// One repository per aggregate root (Agent Lifecycle Context)
#[async_trait]
pub trait AgentRepository: Send + Sync {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent: &Agent,
    ) -> Result<(), RepositoryError>;

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
    ) -> Result<Option<Agent>, RepositoryError>;

    async fn find_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Agent>, RepositoryError>;

    async fn find_by_name_and_version_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Agent>, RepositoryError>;

    async fn list_all_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Agent>, RepositoryError>;

    /// List every agent across every tenant. Used by infrastructure
    /// background tasks (Cortex discovery backfill / drift reconciliation)
    /// that must observe agents under their own owning tenant rather than
    /// a single hardcoded tenant. Each returned [`Agent`] carries its own
    /// `tenant_id` field — callers MUST use it for downstream tenant-scoped
    /// operations.
    async fn list_all(&self) -> Result<Vec<Agent>, RepositoryError>;

    async fn list_versions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<Vec<AgentVersion>, RepositoryError>;

    async fn list_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Agent>, RepositoryError>;

    async fn update_scope(
        &self,
        id: AgentId,
        new_scope: AgentScope,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError>;

    async fn resolve_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Agent>, RepositoryError>;

    /// Fetch an agent by ID, falling through to the global tenant if not found in the requesting tenant.
    async fn find_by_id_visible(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
    ) -> Result<Option<Agent>, RepositoryError>;

    /// Count agents with `status = 'active'` for a tenant (used by quota enforcement).
    async fn count_active(&self, tenant_id: &TenantId) -> Result<u64, RepositoryError>;

    // --- Active and archived rows (AEGIS ADR-148) ---

    /// Every row of the name in the tenant, any status, newest first.
    async fn list_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Agent>, RepositoryError>;

    /// The rows of `listing` whose status `filter` admits. The live lists
    /// above read [`StatusFilter::Active`]: every row not archived.
    async fn list_by_status(
        &self,
        listing: AgentListing<'_>,
        filter: StatusFilter,
    ) -> Result<Vec<Agent>, RepositoryError>;

    /// Set the status of the tenant's row `id`; nothing else of it changes.
    async fn set_status_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
        status: AgentStatus,
    ) -> Result<(), RepositoryError> {
        let mut agent = self
            .find_by_id_for_tenant(tenant_id, id)
            .await?
            .ok_or_else(|| RepositoryError::NotFound(format!("Agent {} not found", id.0)))?;
        agent.status = status;
        self.save_for_tenant(tenant_id, &agent).await
    }

    /// A built-in name keeps one live row, the row of `keep_version`: every
    /// other global row of `name` not archived is archived, and the row of
    /// `keep_version` is made active if it was archived. A name with no
    /// global row of `keep_version` is left as it is. Nothing is deleted.
    /// Answers the ids archived.
    async fn archive_superseded_global(
        &self,
        name: &str,
        keep_version: &str,
    ) -> Result<Vec<AgentId>, RepositoryError> {
        let system = TenantId::system();
        let rows: Vec<Agent> = self
            .list_by_name_for_tenant(&system, name)
            .await?
            .into_iter()
            .filter(|a| a.scope == AgentScope::Global)
            .collect();
        let Some(keep) = rows
            .iter()
            .find(|a| a.manifest.metadata.version == keep_version)
            .map(|a| (a.id, a.status.clone()))
        else {
            return Ok(Vec::new());
        };
        let mut archived = Vec::new();
        for row in &rows {
            if row.id != keep.0 && row.status != AgentStatus::Archived {
                self.set_status_for_tenant(&system, row.id, AgentStatus::Archived)
                    .await?;
                archived.push(row.id);
            }
        }
        if keep.1 == AgentStatus::Archived {
            self.set_status_for_tenant(&system, keep.0, AgentStatus::Active)
                .await?;
        }
        Ok(archived)
    }

    /// Archive or unarchive the tenant's row named by `id_or_name`: a UUID
    /// names one row; a name names the tenant's rows of it, narrowed by
    /// `version`. A built-in's status is set by its deploy, never here.
    async fn change_status(
        &self,
        tenant_id: &TenantId,
        id_or_name: &str,
        version: Option<&str>,
        status: AgentStatus,
    ) -> Result<StatusChange<Agent>, RepositoryError> {
        let rows: Vec<Agent> = match uuid::Uuid::parse_str(id_or_name) {
            Ok(uuid) => self
                .find_by_id_visible(tenant_id, AgentId(uuid))
                .await?
                .into_iter()
                .collect(),
            Err(_) => {
                let mut rows = self.list_by_name_for_tenant(tenant_id, id_or_name).await?;
                if !tenant_id.is_system() {
                    rows.extend(
                        self.list_by_name_for_tenant(&TenantId::system(), id_or_name)
                            .await?
                            .into_iter()
                            .filter(|a| a.scope == AgentScope::Global),
                    );
                }
                rows
            }
        };
        let (own, global): (Vec<Agent>, Vec<Agent>) = rows
            .into_iter()
            .filter(|a| version.is_none_or(|v| a.manifest.metadata.version == v))
            .partition(|a| a.scope == AgentScope::Tenant && &a.tenant_id == tenant_id);
        let mut target = match own.len() {
            0 if !global.is_empty() => return Ok(StatusChange::Global),
            0 => return Ok(StatusChange::NotFound),
            1 => own.into_iter().next().expect("one row"),
            versions => {
                return Ok(StatusChange::Ambiguous {
                    name: own[0].name.clone(),
                    versions,
                })
            }
        };
        self.set_status_for_tenant(tenant_id, target.id, status.clone())
            .await?;
        target.status = status;
        Ok(StatusChange::Changed(target))
    }
}

/// Proof that a caller's operator standing was checked before a read of
/// another tenant's execution by an id its request carried (AEGIS DEC-83 c7,
/// CLAUSE-1040; ADR-096; ADR-097; ADR-129 D17). Such an id is never given to
/// [`ExecutionRepository::find_by_id_unscoped`]; it goes to
/// [`ExecutionRepository::find_by_id_for_operator`], which takes one of
/// these. Only [`OperatorRead::of_identity`] (an operator identity, the REST
/// routes) and [`OperatorRead::of_scope`] (an active operator escalation, the
/// tool path) make one.
#[derive(Debug, Clone)]
pub struct OperatorRead {
    operator: String,
}

impl OperatorRead {
    /// The operator lookup for an authenticated operator identity; `None`
    /// for every other identity kind and for no identity. A service account
    /// is not an operator (it delegates by `X-Tenant-Id`, ADR-100).
    pub fn of_identity(identity: Option<&crate::domain::iam::UserIdentity>) -> Option<Self> {
        match identity {
            Some(identity)
                if matches!(
                    identity.identity_kind,
                    crate::domain::iam::IdentityKind::Operator { .. }
                ) =>
            {
                Some(Self {
                    operator: format!("operator:{}", identity.sub),
                })
            }
            _ => None,
        }
    }

    /// The operator lookup for a dispatch under an active operator
    /// escalation (ADR-129 D17; the escalation is re-checked and audited at
    /// every call, D18, D19); `None` for any other dispatch.
    pub fn of_scope(scope: &crate::domain::iam::TenantScope) -> Option<Self> {
        scope.is_escalated().then(|| Self {
            operator: format!("escalation:{}", scope.authenticated_tenant.as_str()),
        })
    }

    /// Who read: `operator:<sub>` or `escalation:<home tenant>`.
    pub fn operator(&self) -> &str {
        &self.operator
    }
}

/// How many characters of a run's intent a list row holds at most: enough
/// for the summary a list shows.
pub const LISTED_INTENT_CHARS: usize = 2_000;

/// The beginning of `intent`, as a list row holds it.
fn intent_start(intent: &str) -> String {
    intent.chars().take(LISTED_INTENT_CHARS).collect()
}

/// One page of a list, and where the next one begins.
#[derive(Debug, Clone)]
pub struct ListPage<T> {
    pub rows: Vec<T>,
    /// The offset of the first row after this page; `None` on the last.
    pub next_offset: Option<usize>,
}

impl<T> ListPage<T> {
    /// The page of `limit` rows from `offset`, of `rows` read from `offset`
    /// with one row more than `limit`: that row says there is a next page.
    pub fn of(mut rows: Vec<T>, limit: usize, offset: usize) -> Self {
        let more = limit > 0 && rows.len() > limit;
        rows.truncate(limit);
        Self {
            rows,
            next_offset: more.then(|| offset.saturating_add(limit)),
        }
    }
}

/// Which agent executions a list holds.
#[derive(Debug, Clone)]
pub enum ExecutionsOf {
    /// Every tenant's; only an operator may ask it.
    EveryTenant,
    /// One tenant's.
    Tenant(TenantId),
    /// One agent's, in one tenant.
    Agent(TenantId, AgentId),
    /// Those of any of the workflows, in one tenant.
    Workflows(TenantId, Vec<WorkflowId>),
    /// Those `person` started in one tenant and nobody else's: of `agent`
    /// when one is given, and of any of `workflows` when there are some.
    StartedBy {
        tenant: TenantId,
        person: String,
        agent: Option<AgentId>,
        workflows: Vec<WorkflowId>,
    },
    /// Those in one tenant that were started for the workload of `binding`
    /// ([`Execution::workload_binding`]), of `agent` alone when one is given.
    OfWorkload {
        tenant: TenantId,
        binding: uuid::Uuid,
        agent: Option<AgentId>,
    },
    /// Those that are pending or running: of `tenant`, or of every tenant
    /// when it is none, which only an operator may ask; those `person`
    /// started alone when one is given, and of `agent` alone when one is.
    Active {
        tenant: Option<TenantId>,
        person: Option<String>,
        agent: Option<AgentId>,
    },
}

/// An agent execution as a list shows it, without its input and its
/// iterations, which may be large.
#[derive(Debug, Clone)]
pub struct ExecutionListRow {
    pub id: ExecutionId,
    pub agent_id: AgentId,
    pub tenant_id: TenantId,
    pub status: crate::domain::execution::ExecutionStatus,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
    pub iteration_count: usize,
    pub started_by: crate::domain::workload_identity_exchange::RunStarter,
    /// The first [`LISTED_INTENT_CHARS`] characters of the intent, where the
    /// list asked for them.
    pub intent_start: Option<String>,
}

impl ExecutionListRow {
    /// The rows of executions held whole.
    pub fn of_each(executions: Vec<Execution>, with_intent: bool) -> Vec<Self> {
        executions
            .into_iter()
            .map(|execution| Self {
                id: execution.id,
                agent_id: execution.agent_id,
                iteration_count: execution.iterations().len(),
                started_by: execution.started_by(),
                intent_start: execution
                    .input
                    .intent
                    .as_deref()
                    .filter(|_| with_intent)
                    .map(intent_start),
                tenant_id: execution.tenant_id,
                status: execution.status,
                started_at: execution.started_at,
                ended_at: execution.ended_at,
            })
            .collect()
    }
}

/// Which workflow runs a list holds.
#[derive(Debug, Clone)]
pub enum WorkflowRunsOf {
    /// Every tenant's; only an operator may ask it.
    EveryTenant,
    /// One tenant's.
    Tenant(TenantId),
    /// One workflow's, in one tenant.
    Workflow(TenantId, WorkflowId),
    /// Those that are pending or running: of `tenant`, or of every tenant
    /// when it is none, which only an operator may ask; and of `workflow`
    /// alone when one is given.
    Active {
        tenant: Option<TenantId>,
        workflow: Option<WorkflowId>,
    },
}

/// A workflow run as a list shows it, without its input, its blackboard and
/// its outputs, which may be large.
#[derive(Debug, Clone)]
pub struct WorkflowRunListRow {
    pub id: ExecutionId,
    pub workflow_id: WorkflowId,
    pub tenant_id: TenantId,
    pub status: crate::domain::execution::ExecutionStatus,
    pub current_state: crate::domain::workflow::StateName,
    pub running_states: Vec<crate::domain::workflow::StateName>,
    pub edge_id: Option<uuid::Uuid>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub last_transition_at: chrono::DateTime<chrono::Utc>,
    pub started_by: crate::domain::workload_identity_exchange::RunStarter,
    /// Where the run came from, as
    /// [`WorkflowExecution::origin`](crate::domain::workflow::WorkflowExecution::origin)
    /// says it.
    pub origin: serde_json::Value,
    /// The first [`LISTED_INTENT_CHARS`] characters of the input's `intent`,
    /// where the list asked for them.
    pub intent_start: Option<String>,
}

impl WorkflowRunListRow {
    /// The rows of runs held whole.
    pub fn of_each(
        runs: Vec<crate::domain::workflow::WorkflowExecution>,
        with_intent: bool,
    ) -> Vec<Self> {
        runs.into_iter()
            .map(|run| Self {
                id: run.id,
                workflow_id: run.workflow_id,
                started_by: run.started_by(),
                origin: run.origin(),
                intent_start: run
                    .input
                    .get("intent")
                    .and_then(|intent| intent.as_str())
                    .filter(|_| with_intent)
                    .map(intent_start),
                tenant_id: run.tenant_id,
                status: run.status,
                current_state: run.current_state,
                running_states: run.running_states,
                edge_id: run.edge_id,
                started_at: run.started_at,
                last_transition_at: run.last_transition_at,
            })
            .collect()
    }
}

/// Repository interface for Execution aggregates
/// One repository per aggregate root (Execution Context)
#[async_trait]
pub trait ExecutionRepository: Send + Sync {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<(), RepositoryError>;

    /// Write the end of `execution` (completed, failed or cancelled) in one
    /// write, only when its record has none yet. `true` when this call wrote
    /// it; `false` when the record had already ended, which it leaves as it
    /// is. Every end of a run is written here, and only the caller answered
    /// `true` publishes the run's end, so a run has one end and it is told
    /// once. [`Self::save_for_tenant`] never changes an end either.
    async fn end_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<bool, RepositoryError>;

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError>;

    async fn find_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError>;

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError>;

    /// The step executions of one workflow execution, oldest first: every
    /// execution of `tenant_id` whose input names `workflow_execution_id`
    /// (AEGIS ADR-005 I9, P4).
    async fn find_by_workflow_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: uuid::Uuid,
    ) -> Result<Vec<Execution>, RepositoryError>;

    /// The step executions of one workflow execution, oldest first, each
    /// read on its own: a step whose row cannot be read is its id with the
    /// error, never left out (AEGIS ADR-131 U32, U32a: `steps_unread`). The
    /// default reads them all at once, as
    /// [`Self::find_by_workflow_execution_for_tenant`] does; an implementation
    /// that loads its rows one by one overrides it.
    #[allow(clippy::type_complexity)]
    async fn read_steps_of_workflow_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: uuid::Uuid,
    ) -> Result<Vec<Result<Execution, (ExecutionId, RepositoryError)>>, RepositoryError> {
        Ok(self
            .find_by_workflow_execution_for_tenant(tenant_id, workflow_execution_id)
            .await?
            .into_iter()
            .map(Ok)
            .collect())
    }

    /// The executions of any of `workflow_ids`, newest first, at most
    /// `limit` (AEGIS ADR-148: a name's executions are every version's).
    /// The default reads each id in turn; a repository that can read them
    /// at once overrides it.
    async fn find_by_workflows_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_ids: &[WorkflowId],
        limit: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let mut all: Vec<Execution> = Vec::new();
        for id in workflow_ids {
            for execution in self
                .find_by_workflow_for_tenant(tenant_id, *id, limit, 0)
                .await?
            {
                if !all.iter().any(|e| e.id == execution.id) {
                    all.push(execution);
                }
            }
        }
        all.sort_by_key(|e| std::cmp::Reverse(e.started_at));
        all.truncate(limit);
        Ok(all)
    }

    async fn find_recent_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError>;

    /// The executions of `tenant_id` that `person` started, newest first: the
    /// `limit` rows after the first `offset`, of `agent_id` when one is
    /// given, and of any of `workflow_ids` when there are some. What a person
    /// is shown in a company's own tenant.
    ///
    /// A store that does not override it answers an error, never the rows of
    /// somebody else.
    async fn find_started_by_for_tenant(
        &self,
        tenant_id: &TenantId,
        person: &str,
        agent_id: Option<AgentId>,
        workflow_ids: &[WorkflowId],
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let _ = (tenant_id, person, agent_id, workflow_ids, limit, offset);
        Err(RepositoryError::Unknown(
            "this execution store does not list by who started a run".to_string(),
        ))
    }

    /// The executions [`ExecutionsOf::OfWorkload`] names, newest first: the
    /// `limit` after the first `offset`. It pages every execution of the
    /// agent, or of the tenant when none is given; the Postgres repository
    /// answers its rows ([`Self::list_rows`]) without it.
    async fn list_of_workload(
        &self,
        tenant_id: &TenantId,
        binding: uuid::Uuid,
        agent_id: Option<AgentId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        const PAGE: usize = 500;
        let mut found = Vec::new();
        let mut from = 0;
        loop {
            let page = match agent_id {
                Some(agent_id) => {
                    self.find_by_agent_for_tenant(tenant_id, agent_id, PAGE, from)
                        .await?
                }
                None => self.find_recent_for_tenant(tenant_id, PAGE, from).await?,
            };
            let read = page.len();
            found.extend(
                page.into_iter()
                    .filter(|execution| execution.workload_binding() == Some(binding)),
            );
            if read < PAGE || found.len() >= offset.saturating_add(limit) {
                break;
            }
            from += read;
        }
        Ok(found.into_iter().skip(offset).take(limit).collect())
    }

    /// The executions that are pending or running, newest first, as
    /// [`ExecutionsOf::Active`] names them: the `limit` after the first
    /// `offset`. It pages every execution; the Postgres repository answers
    /// its rows ([`Self::list_rows`]) without it.
    async fn list_active(
        &self,
        tenant_id: Option<&TenantId>,
        person: Option<&str>,
        agent_id: Option<AgentId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        const PAGE: usize = 500;
        let mut active = Vec::new();
        let mut from = 0;
        loop {
            let page = match tenant_id {
                Some(tenant_id) => self.find_recent_for_tenant(tenant_id, PAGE, from).await?,
                None => self.list_recent_all_paginated(PAGE, from).await?,
            };
            let read = page.len();
            active.extend(page.into_iter().filter(|execution| {
                matches!(
                    execution.status,
                    crate::domain::execution::ExecutionStatus::Pending
                        | crate::domain::execution::ExecutionStatus::Running
                ) && agent_id.is_none_or(|id| id == execution.agent_id)
                    && person
                        .is_none_or(|sub| execution.initiating_user_sub.as_deref() == Some(sub))
            }));
            if read < PAGE || active.len() >= offset.saturating_add(limit) {
                break;
            }
            from += read;
        }
        Ok(active.into_iter().skip(offset).take(limit).collect())
    }

    /// List recent executions across every tenant, newest first.
    ///
    /// Used by `list_executions_handler` and `dashboard_summary_handler`
    /// when the caller is an operator (cross-tenant aggregation, ADR-097).
    /// Each returned [`Execution`] carries its own `tenant_id`; callers
    /// MUST surface it in user-facing responses.
    async fn list_recent_all_paginated(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError>;

    /// The rows a list of `of` shows: newest first, runs of one instant by
    /// id, at most `limit` after the first `offset`; with the beginning of
    /// each intent where `with_intent` asks for it. What a list reads
    /// instead of whole executions.
    ///
    /// The default implementation reads the executions whole; the Postgres
    /// repository reads the columns a row holds and no others.
    async fn list_rows(
        &self,
        of: &ExecutionsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ExecutionListRow>, RepositoryError> {
        let executions = match of {
            ExecutionsOf::EveryTenant => self.list_recent_all_paginated(limit, offset).await?,
            ExecutionsOf::Tenant(tenant) => {
                self.find_recent_for_tenant(tenant, limit, offset).await?
            }
            ExecutionsOf::Agent(tenant, agent) => {
                self.find_by_agent_for_tenant(tenant, *agent, limit, offset)
                    .await?
            }
            ExecutionsOf::Workflows(tenant, workflows) => self
                .find_by_workflows_for_tenant(tenant, workflows, offset.saturating_add(limit))
                .await?
                .into_iter()
                .skip(offset)
                .collect(),
            ExecutionsOf::StartedBy {
                tenant,
                person,
                agent,
                workflows,
            } => {
                self.find_started_by_for_tenant(tenant, person, *agent, workflows, limit, offset)
                    .await?
            }
            ExecutionsOf::OfWorkload {
                tenant,
                binding,
                agent,
            } => {
                self.list_of_workload(tenant, *binding, *agent, limit, offset)
                    .await?
            }
            ExecutionsOf::Active {
                tenant,
                person,
                agent,
            } => {
                self.list_active(tenant.as_ref(), person.as_deref(), *agent, limit, offset)
                    .await?
            }
        };
        Ok(ExecutionListRow::of_each(executions, with_intent))
    }

    async fn count_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<i64, RepositoryError>;

    /// Look up an execution by ID without a tenant filter.
    ///
    /// This is an internal service-to-service method. It intentionally bypasses tenant
    /// isolation because the caller already holds a trusted `ExecutionId` (orchestrator-
    /// provisioned, not user-supplied). The returned execution carries its own `tenant_id`
    /// field which the caller MUST use for all downstream tenant-scoped operations.
    async fn find_by_id_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError>;

    /// The tenant holding execution `id`, for an operator's read of it
    /// (AEGIS DEC-83 c7). Called only by [`Self::find_by_id_for_operator`].
    /// A store that does not override it answers an error, so an operator
    /// read against it fails closed.
    async fn tenant_of_execution_for_operator(
        &self,
        operator: &OperatorRead,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        let _ = (operator, id);
        Err(RepositoryError::Unknown(
            "this execution store answers no operator lookup".to_string(),
        ))
    }

    /// An operator's read of execution `id` in whatever tenant holds it, the
    /// explicit cross-tenant lookup for an id a request carried (AEGIS DEC-83
    /// c7, CLAUSE-1040; ADR-097; ADR-129 D17). The [`OperatorRead`] proves the
    /// operator standing was checked before the read; the read is audited
    /// (`aegis::audit`) and made through [`Self::find_by_id_for_tenant`] in
    /// the execution's own tenant, never through `find_by_id_unscoped`.
    /// `None` when no tenant holds `id`.
    async fn find_by_id_for_operator(
        &self,
        operator: &OperatorRead,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let Some(tenant_id) = self.tenant_of_execution_for_operator(operator, id).await? else {
            return Ok(None);
        };
        tracing::info!(
            target: "aegis::audit",
            operator = operator.operator(),
            execution_id = %id.0,
            tenant_id = tenant_id.as_str(),
            "operator cross-tenant execution read (DEC-83 c7)"
        );
        self.find_by_id_for_tenant(&tenant_id, id).await
    }

    /// The run's record alone, for a caller that reads no step of it and for
    /// one that changes the record and saves it (aegis-architecture
    /// ITEM-642). Where a store keeps the steps of a run in rows of their
    /// own, this read loads none of them: an iteration holds only the steps
    /// stored in the record itself, as a run stored before the rows has
    /// them. Every other read holds a run's steps whole, from both places. A
    /// save of what this read answered loses no step. The default is the
    /// whole read, for a store that keeps a run in one piece.
    async fn find_record_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        self.find_by_id_for_tenant(tenant_id, id).await
    }

    /// [`Self::find_record_for_tenant`] without a tenant filter, under the
    /// trust rules of [`Self::find_by_id_unscoped`].
    async fn find_record_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        self.find_by_id_unscoped(id).await
    }

    /// [`Self::find_by_id_for_operator`] for the run's record alone
    /// ([`Self::find_record_for_tenant`]): the same audited lookup in the
    /// execution's own tenant.
    async fn find_record_for_operator(
        &self,
        operator: &OperatorRead,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let Some(tenant_id) = self.tenant_of_execution_for_operator(operator, id).await? else {
            return Ok(None);
        };
        tracing::info!(
            target: "aegis::audit",
            operator = operator.operator(),
            execution_id = %id.0,
            tenant_id = tenant_id.as_str(),
            "operator cross-tenant execution read (DEC-83 c7)"
        );
        self.find_record_for_tenant(&tenant_id, id).await
    }

    /// Store the steps of try `iteration` of the tenant's execution `id` as
    /// they stand: afterwards the try holds exactly `steps`, in their order
    /// (aegis-architecture ITEM-642). A store that keeps each step in a row
    /// of its own writes only the steps that are new or changed, never the
    /// run's other steps and never its record, and only while this process
    /// may write the run (ADR-152 D5.2): all of the call's steps are stored
    /// or none. An execution that is not the tenant's, or has no such try,
    /// is `NotFound`.
    ///
    /// The default reads the run, sets the try's steps and saves it, for a
    /// store that keeps a run in one piece.
    async fn store_steps_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
        iteration: u8,
        steps: &[crate::domain::execution::TrajectoryStep],
    ) -> Result<(), RepositoryError> {
        let Some(mut execution) = self.find_by_id_for_tenant(tenant_id, id).await? else {
            return Err(RepositoryError::NotFound(format!("execution {id}")));
        };
        execution
            .store_iteration_trajectory(iteration, steps.to_vec())
            .map_err(|e| RepositoryError::NotFound(format!("execution {id}: {e}")))?;
        self.save_for_tenant(tenant_id, &execution).await
    }

    /// Count executions with `status IN ('running', 'pending')` for a tenant (quota enforcement).
    async fn count_running(&self, tenant_id: &TenantId) -> Result<u64, RepositoryError>;

    /// The executions an earlier orchestrator process left `pending` or
    /// `running`, newest first: outside a cluster every such execution of
    /// every tenant; on a cluster node those an earlier incarnation of this
    /// node owns and those no process owns (written outside the cluster),
    /// which the current incarnation takes (ADR-152 D5.6, Update of
    /// 2026-12-12), never another live node's.
    ///
    /// Called once, at start-up, by the pass that ends them
    /// ([`crate::application::execution::fail_executions_cut_by_restart`]).
    /// Each returned [`Execution`] carries its own `tenant_id`, which the
    /// caller MUST use for the write that follows.
    ///
    /// A repository that cannot list them answers an error rather than an
    /// empty list, so the pass reports that it could not run instead of
    /// reporting that there was nothing to end.
    /// Record that a cancel was asked for (ADR-152 D5.4): an execution of
    /// the tenant still `pending` or `running` gets `cancel_requested_at`.
    /// `Some(owner)` when it was recorded, the owner being `None` for a run
    /// no cluster node claimed; `None` when there is no such unfinished
    /// execution or the repository does not record cancels.
    async fn request_cancel(
        &self,
        _tenant_id: &TenantId,
        _id: ExecutionId,
    ) -> Result<Option<Option<crate::domain::cluster::NodeId>>, RepositoryError> {
        Ok(None)
    }

    /// Whether a cancel was recorded for the execution (ADR-152 D5.4).
    async fn cancel_requested(&self, _id: ExecutionId) -> Result<bool, RepositoryError> {
        Ok(false)
    }

    async fn take_unfinished_left_by_earlier_process(
        &self,
    ) -> Result<Vec<Execution>, RepositoryError> {
        Err(RepositoryError::Unknown(
            "this execution repository does not list unfinished executions".to_string(),
        ))
    }

    /// The executions below `id` in the tenant that are still `pending` or
    /// `running`, oldest first: those whose parent it is, and theirs, also
    /// below one that has ended. A cancel of `id` ends them too.
    async fn unfinished_below_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _id: ExecutionId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        Err(RepositoryError::Unknown(
            "this execution repository does not list the executions below one".to_string(),
        ))
    }

    /// The tenant's executions that are still `pending` or `running`, on
    /// whichever node, oldest first. A suspension of the tenant ends them
    /// (ADR-073 §6).
    ///
    /// A repository that cannot list them answers an error rather than an
    /// empty list, so none is taken for ended.
    async fn unfinished_for_tenant(
        &self,
        _tenant_id: &TenantId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        Err(RepositoryError::Unknown(
            "this execution repository does not list a tenant's unfinished executions".to_string(),
        ))
    }

    /// The executions this process may end that are still `pending` or
    /// `running`: outside a cluster every such execution of every tenant; on
    /// a cluster node those its current incarnation owns at epoch 0 (ADR-152
    /// D5.2), never a peer's or an earlier incarnation's. The sweep of
    /// executions past their deadline reads them (ADR-040, Update of
    /// 2026-12-12).
    async fn unfinished_of_this_process(&self) -> Result<Vec<Execution>, RepositoryError> {
        Err(RepositoryError::Unknown(
            "this execution repository does not list unfinished executions".to_string(),
        ))
    }
}

/// An inline spec's ephemeral workflow version (AEGIS ADR-173 D2, D4): the
/// workflow under the dispatch's name and sha256 version, the spec's exact
/// bytes, AEGIS's sha256 of them, and who registered it.
#[derive(Debug, Clone)]
pub struct EphemeralWorkflowVersion {
    pub workflow: Workflow,
    pub source: String,
    pub content_sha256: String,
    pub registered_by: String,
}

/// Repository interface for Workflow aggregates
/// One repository per aggregate root (Workflow Context)
///
/// Every read by name or list leaves ephemeral versions out (ADR-173 D5,
/// D6); a read by id finds one, as an execution's does.
#[async_trait]
pub trait WorkflowRepository: Send + Sync {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> Result<(), RepositoryError>;

    /// Save a version as its registration leaves it, with
    /// `acknowledged_open_secrets`, the [`Workflow::open_secret_variables`]
    /// the person registering it acknowledged, in place of any it had. A
    /// version saved any other way has none. A store that keeps no such list
    /// drops it, so an open step of the version is given no secret.
    async fn save_registered_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
        _acknowledged_open_secrets: &[String],
    ) -> Result<(), RepositoryError> {
        self.save_for_tenant(tenant_id, workflow).await
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
    ) -> Result<Option<Workflow>, RepositoryError>;

    async fn find_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError>;

    async fn find_by_name_and_version_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Workflow>, RepositoryError>;

    /// List all versions of a workflow by name for a tenant (newest first).
    async fn list_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Workflow>, RepositoryError>;

    async fn list_all_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Workflow>, RepositoryError>;

    /// List every workflow across every tenant. Used by infrastructure
    /// background tasks (Cortex discovery backfill / drift reconciliation)
    /// that must observe workflows under their own owning tenant rather
    /// than a single hardcoded tenant. Each returned [`Workflow`] carries
    /// its own `tenant_id` field — callers MUST use it for downstream
    /// tenant-scoped operations.
    async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError>;

    // --- Scope-aware methods (ADR-076) ---

    /// Resolve a workflow by name using the two-level scope hierarchy.
    /// Priority: Tenant > Global (narrowest wins).
    async fn resolve_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError>;

    /// Resolve a workflow by name and version using the scope hierarchy.
    async fn resolve_by_name_and_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Workflow>, RepositoryError>;

    /// List all workflows visible within a tenant (tenant + global).
    async fn list_visible(&self, tenant_id: &TenantId) -> Result<Vec<Workflow>, RepositoryError>;

    /// List only global-scope workflows.
    async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError>;

    /// Fetch a workflow by name, falling through to the global tenant if not found in the requesting tenant.
    async fn find_by_name_visible(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError>;

    /// Update the scope of an existing workflow (for promote/demote).
    async fn update_scope(
        &self,
        id: WorkflowId,
        new_scope: WorkflowScope,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError>;

    /// The id under which the worker's definitions hold the tenant's
    /// `name@version` of `scope`, whether or not a workflow of that id is
    /// stored here. A store that keeps no definitions holds none.
    async fn definition_id_held(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
        _version: &str,
        _scope: &WorkflowScope,
    ) -> Result<Option<WorkflowId>, RepositoryError> {
        Ok(None)
    }

    /// The tenant's ephemeral version `name@version` (ADR-173 D2). A store
    /// that keeps none finds none.
    async fn find_ephemeral_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
        _version: &str,
    ) -> Result<Option<EphemeralWorkflowVersion>, RepositoryError> {
        Ok(None)
    }

    /// Whether any of the tenant's ephemeral versions is named `name`
    /// (ADR-173 D5). A store that keeps none holds no such name.
    async fn ephemeral_name_exists(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
    ) -> Result<bool, RepositoryError> {
        Ok(false)
    }

    /// Stores `version` unless its `name@version` is stored already, and
    /// answers the version stored: the first bytes stored under a version
    /// win (ADR-173 D2). A store that keeps none refuses it.
    async fn save_ephemeral_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _version: &EphemeralWorkflowVersion,
    ) -> Result<EphemeralWorkflowVersion, RepositoryError> {
        Err(RepositoryError::Database(
            "this workflow store keeps no ephemeral versions".to_string(),
        ))
    }

    /// The ephemeral versions of `listing` whose status `filter` admits, of
    /// `name` alone where one is given, newest first within a name. No other
    /// list reads them (ADR-173 D6). A store that keeps none lists none.
    async fn list_ephemeral(
        &self,
        _listing: WorkflowListing<'_>,
        _filter: StatusFilter,
        _name: Option<&str>,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        Ok(Vec::new())
    }

    /// What a list shows a caller: the rows of [`Self::list_by_status`] and,
    /// after them, the ephemeral versions where `include_ephemeral` asks for
    /// them (ADR-173 D6). Each row says whether it is an ephemeral version.
    async fn list_shown(
        &self,
        listing: WorkflowListing<'_>,
        filter: StatusFilter,
        include_ephemeral: bool,
    ) -> Result<Vec<(Workflow, bool)>, RepositoryError> {
        let rows = self.list_by_status(listing, filter).await?;
        let mut shown: Vec<(Workflow, bool)> = rows.into_iter().map(|w| (w, false)).collect();
        if include_ephemeral {
            let rows = self.list_ephemeral(listing, filter, None).await?;
            shown.extend(rows.into_iter().map(|w| (w, true)));
        }
        Ok(shown)
    }

    /// Fetch a workflow by ID, falling through to the system tenant if not found in the requesting tenant.
    ///
    /// The default implementation performs two sequential `find_by_id_for_tenant` calls.
    /// Repository implementations may override this with a single-pass query if desired.
    async fn find_by_id_visible(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
    ) -> Result<Option<Workflow>, RepositoryError> {
        if let Some(workflow) = self.find_by_id_for_tenant(tenant_id, id).await? {
            return Ok(Some(workflow));
        }
        self.find_by_id_for_tenant(&TenantId::system(), id).await
    }

    /// What a run names each of `ids` by that `tenant_id` sees, as
    /// [`Self::find_by_id_visible`] finds each: an ephemeral version as
    /// `<name>@<version>`, any other workflow by its name (ADR-173 D6). An id
    /// it does not find has none.
    ///
    /// The default implementation reads each workflow whole; the Postgres
    /// repository reads the names in one query.
    async fn names_visible(
        &self,
        tenant_id: &TenantId,
        ids: &[WorkflowId],
    ) -> Result<std::collections::HashMap<WorkflowId, String>, RepositoryError> {
        let mut names = std::collections::HashMap::new();
        for id in ids {
            if names.contains_key(id) {
                continue;
            }
            let Some(workflow) = self.find_by_id_visible(tenant_id, *id).await? else {
                continue;
            };
            let name = workflow.metadata.name;
            let version = workflow.metadata.version.unwrap_or_default();
            let ephemeral = self
                .find_ephemeral_for_tenant(tenant_id, &name, &version)
                .await?
                .is_some_and(|held| held.workflow.id == *id);
            let name = if ephemeral {
                format!("{name}@{version}")
            } else {
                name
            };
            names.insert(*id, name);
        }
        Ok(names)
    }

    /// What a run names the workflow `id` by, as [`Self::names_visible`]
    /// answers it.
    async fn name_visible(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
    ) -> Result<Option<String>, RepositoryError> {
        Ok(self.names_visible(tenant_id, &[id]).await?.remove(&id))
    }

    /// Fetch a workflow by ID, checking the requesting tenant first then falling through to the
    /// system tenant. Returns `Ok(Some(...))` if found in either tenant, `Ok(None)` if absent
    /// in both. Mirrors the agent visibility pattern.
    async fn get_workflow_visible(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
    ) -> anyhow::Result<crate::domain::workflow::Workflow> {
        self.find_by_id_visible(tenant_id, id)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("Workflow not found"))
    }

    // --- Active and archived rows (AEGIS ADR-148) ---

    /// The rows of `listing` whose status `filter` admits. The live lists
    /// above read [`StatusFilter::Active`]; a repository that keeps no
    /// archived rows answers the active ones and refuses the others.
    async fn list_by_status(
        &self,
        listing: WorkflowListing<'_>,
        filter: StatusFilter,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        if filter != StatusFilter::Active {
            return Err(RepositoryError::Unknown(
                "this workflow repository does not list archived workflows".to_string(),
            ));
        }
        match listing {
            WorkflowListing::All => self.list_all().await,
            WorkflowListing::Global => self.list_global().await,
            WorkflowListing::Visible(tenant_id) => self.list_visible(tenant_id).await,
            WorkflowListing::Tenant(tenant_id) => self.list_all_for_tenant(tenant_id).await,
        }
    }

    /// Set the status of the tenant's row `id`; nothing else of it changes.
    async fn set_status_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
        status: WorkflowStatus,
    ) -> Result<(), RepositoryError> {
        let mut workflow = self
            .find_by_id_for_tenant(tenant_id, id)
            .await?
            .ok_or_else(|| RepositoryError::NotFound(format!("Workflow {} not found", id.0)))?;
        workflow.status = status;
        self.save_for_tenant(tenant_id, &workflow).await
    }

    /// A built-in name keeps one active row, the row of `keep_version`
    /// (A9): every other global row of `name` that is active is archived,
    /// and the row of `keep_version` is made active. A name with no global
    /// row of `keep_version`, as when its deploy failed, is left as it is.
    /// Nothing is deleted. Answers the ids archived.
    async fn archive_superseded_global(
        &self,
        name: &str,
        keep_version: &str,
    ) -> Result<Vec<WorkflowId>, RepositoryError> {
        let system = TenantId::system();
        let rows: Vec<Workflow> = self
            .list_by_name_for_tenant(&system, name)
            .await?
            .into_iter()
            .filter(|w| w.scope == WorkflowScope::Global && w.tenant_id.is_system())
            .collect();
        let Some(keep) = rows
            .iter()
            .find(|w| w.metadata.version.as_deref() == Some(keep_version))
            .map(|w| (w.id, w.status))
        else {
            return Ok(Vec::new());
        };
        let mut archived = Vec::new();
        for row in &rows {
            if row.id != keep.0 && row.status == WorkflowStatus::Active {
                self.set_status_for_tenant(&system, row.id, WorkflowStatus::Archived)
                    .await?;
                archived.push(row.id);
            }
        }
        if keep.1 != WorkflowStatus::Active {
            self.set_status_for_tenant(&system, keep.0, WorkflowStatus::Active)
                .await?;
        }
        Ok(archived)
    }

    /// Archive or unarchive the tenant's row named by `id_or_name`: a UUID
    /// names one row; a name names the tenant's rows of it, narrowed by
    /// `version`. A built-in's status is set by its deploy, never here.
    async fn change_status(
        &self,
        tenant_id: &TenantId,
        id_or_name: &str,
        version: Option<&str>,
        status: WorkflowStatus,
    ) -> Result<StatusChange<Workflow>, RepositoryError> {
        let rows: Vec<Workflow> = match uuid::Uuid::parse_str(id_or_name) {
            Ok(uuid) => self
                .find_by_id_for_tenant(tenant_id, WorkflowId(uuid))
                .await?
                .into_iter()
                .collect(),
            Err(_) => self.list_by_name_for_tenant(tenant_id, id_or_name).await?,
        };
        let (own, global): (Vec<Workflow>, Vec<Workflow>) = rows
            .into_iter()
            .filter(|w| version.is_none_or(|v| w.metadata.version.as_deref() == Some(v)))
            .partition(|w| w.scope == WorkflowScope::Tenant && &w.tenant_id == tenant_id);
        let mut target = match own.len() {
            0 if !global.is_empty() => return Ok(StatusChange::Global),
            0 => return Ok(StatusChange::NotFound),
            1 => own.into_iter().next().expect("one row"),
            versions => {
                return Ok(StatusChange::Ambiguous {
                    name: own[0].metadata.name.clone(),
                    versions,
                })
            }
        };
        self.set_status_for_tenant(tenant_id, target.id, status)
            .await?;
        target.status = status;
        Ok(StatusChange::Changed(target))
    }

    /// Every version's id of the name the tenant sees, any status: its own
    /// rows and the global rows. A name's executions roll up to these.
    async fn version_ids_visible(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<WorkflowId>, RepositoryError> {
        let mut rows = self.list_by_name_for_tenant(tenant_id, name).await?;
        if !tenant_id.is_system() {
            rows.extend(
                self.list_by_name_for_tenant(&TenantId::system(), name)
                    .await?
                    .into_iter()
                    .filter(|w| w.scope == WorkflowScope::Global),
            );
        }
        let mut ids: Vec<WorkflowId> = Vec::new();
        for row in rows {
            if !ids.contains(&row.id) {
                ids.push(row.id);
            }
        }
        Ok(ids)
    }
}

/// What became of a child run that was to be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildSaved {
    Saved,
    /// A run with this id is recorded already. Nothing was changed.
    AlreadyThere,
    /// As many runs as allowed are recorded. Nothing was changed.
    LimitReached,
}

/// Repository interface for WorkflowExecution aggregates
/// One repository per aggregate root (Workflow Execution Context)
#[async_trait]
pub trait WorkflowExecutionRepository: Send + Sync {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<(), RepositoryError>;

    /// Record the new run `child`, unless `at_most` runs were recorded this
    /// way below `first`, the run at the top of its tree. Counted and recorded
    /// in one step, so children told of at the same moment cannot pass the
    /// limit together. The default refuses: a store that cannot count records
    /// no child.
    async fn save_child_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _first: ExecutionId,
        _child: &crate::domain::workflow::WorkflowExecution,
        _at_most: u32,
    ) -> Result<ChildSaved, RepositoryError> {
        Err(RepositoryError::Unknown(
            "this store records no child runs".to_string(),
        ))
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<crate::domain::workflow::WorkflowExecution>, RepositoryError>;

    async fn find_active_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError>;

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError>;

    async fn list_paginated_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError>;

    /// List workflow executions across every tenant, newest first.
    ///
    /// Operator-only cross-tenant aggregation path (ADR-097). Each returned
    /// [`WorkflowExecution`](crate::domain::workflow::WorkflowExecution)
    /// carries its own `tenant_id`; callers MUST surface it in user-facing
    /// responses.
    async fn list_paginated_all(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError>;

    /// The runs that are pending or running, newest first (zaru ITEM-2054):
    /// of `tenant_id`, or of every tenant when it is none, which only an
    /// operator may ask; and of `workflow_id` alone when one is given.
    ///
    /// The default implementation pages every run; the Postgres repository
    /// asks for the active ones.
    async fn list_active(
        &self,
        tenant_id: Option<&TenantId>,
        workflow_id: Option<crate::domain::workflow::WorkflowId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
        const PAGE: usize = 500;
        let mut active = Vec::new();
        let mut from = 0;
        loop {
            let page = match tenant_id {
                Some(tenant_id) => {
                    self.list_paginated_for_tenant(tenant_id, PAGE, from)
                        .await?
                }
                None => self.list_paginated_all(PAGE, from).await?,
            };
            let read = page.len();
            active.extend(page.into_iter().filter(|run| {
                matches!(
                    run.status,
                    crate::domain::execution::ExecutionStatus::Pending
                        | crate::domain::execution::ExecutionStatus::Running
                ) && workflow_id.is_none_or(|id| id == run.workflow_id)
            }));
            if read < PAGE || active.len() >= offset.saturating_add(limit) {
                break;
            }
            from += read;
        }
        Ok(active.into_iter().skip(offset).take(limit).collect())
    }

    /// The rows a list of `of` shows: newest first, runs of one instant by
    /// id, at most `limit` after the first `offset`; with the beginning of
    /// each input's `intent` where `with_intent` asks for it. What a list
    /// reads instead of whole runs.
    ///
    /// The default implementation reads the runs whole; the Postgres
    /// repository reads the columns a row holds and no others.
    async fn list_rows(
        &self,
        of: &WorkflowRunsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowRunListRow>, RepositoryError> {
        let runs = match of {
            WorkflowRunsOf::EveryTenant => self.list_paginated_all(limit, offset).await?,
            WorkflowRunsOf::Tenant(tenant) => {
                self.list_paginated_for_tenant(tenant, limit, offset)
                    .await?
            }
            WorkflowRunsOf::Workflow(tenant, workflow) => {
                self.find_by_workflow_for_tenant(tenant, *workflow, limit, offset)
                    .await?
            }
            WorkflowRunsOf::Active { tenant, workflow } => {
                self.list_active(tenant.as_ref(), *workflow, limit, offset)
                    .await?
            }
        };
        Ok(WorkflowRunListRow::of_each(runs, with_intent))
    }

    async fn count_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
    ) -> Result<i64, RepositoryError>;

    /// The workflow executions of any of `workflow_ids` (AEGIS ADR-148: a
    /// name's count is every version's). The default sums each id's count.
    async fn count_by_workflows_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_ids: &[crate::domain::workflow::WorkflowId],
    ) -> Result<i64, RepositoryError> {
        let mut total = 0;
        for id in workflow_ids {
            total += self.count_by_workflow_for_tenant(tenant_id, *id).await?;
        }
        Ok(total)
    }

    /// Mark `state` running on the execution's record (AEGIS ADR-015, Update
    /// of 2026-12-19, `needs`, item 9), atomically, so two states entered at
    /// once are both kept. A run already ended is left alone.
    async fn add_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        state: &crate::domain::workflow::StateName,
    ) -> Result<(), RepositoryError>;

    /// Take `state` off the execution's running states, atomically.
    async fn remove_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        state: &crate::domain::workflow::StateName,
    ) -> Result<(), RepositoryError>;

    /// [`Self::save_for_tenant`] for a run whose start is done, unless its
    /// record is no longer pending: ended meanwhile, it stays ended. Answers
    /// whether it was saved. By default a store saves it either way.
    async fn save_started(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        self.save_for_tenant(tenant_id, execution).await?;
        Ok(true)
    }

    /// [`Self::save_for_tenant`] for a run that goes on, unless its record has
    /// ended meanwhile: ended, it stays ended. Answers whether it was saved.
    /// By default a store saves it either way.
    async fn save_unfinished(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        self.save_for_tenant(tenant_id, execution).await?;
        Ok(true)
    }

    /// Write the end of `execution` (completed, failed or cancelled), only
    /// when its record has none yet. `true` when this call wrote it; `false`
    /// when the record had already ended, which it leaves as it is. An end of
    /// a workflow run is written here, and the caller answered `true`
    /// publishes it and counts it, so a run has one end. On an error the end
    /// may have been written: it is told when the record says so, by the
    /// same call or by whoever asks again, so an end is told at least once
    /// and a listener may hear it twice.
    /// The condition is part of the write itself, as in
    /// [`Self::save_unfinished`], which this is by default: several servers
    /// write, and a look at the record before the write does not hold them
    /// apart.
    async fn save_end(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        self.save_unfinished(tenant_id, execution).await
    }

    /// Give the edge host `edge` to `execution_id`, a run that is pending and
    /// has no other, unless another run of the tenant that has not ended has it (DEC-117
    /// clause 16: a runner takes one run at a time). Answers whether the run
    /// has it now. Of two runs that ask at once, on any server, one gets it. By
    /// default a store gives none.
    async fn claim_edge_host(
        &self,
        _tenant_id: &TenantId,
        _execution_id: ExecutionId,
        _edge: uuid::Uuid,
    ) -> Result<bool, RepositoryError> {
        Ok(false)
    }

    /// Persist Temporal workflow/run linkage for an already-created workflow execution.
    async fn update_temporal_linkage_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        temporal_workflow_id: &str,
        temporal_run_id: &str,
    ) -> Result<(), RepositoryError>;

    /// Append an execution event to the event sourcing audit trail (idempotent)
    async fn append_event(
        &self,
        execution_id: ExecutionId,
        sequence_number: i64,
        event_type: String,
        payload: serde_json::Value,
        iteration_number: Option<u8>,
    ) -> Result<(), RepositoryError>;

    /// Retrieve the persisted audit-trail events for a workflow execution in
    /// sequence order, with pagination support.
    ///
    /// Returns an empty `Vec` if no events have been persisted yet (e.g. the
    /// in-memory reference implementation).
    async fn find_events_by_execution(
        &self,
        id: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError>;

    /// The worker's events of the run `id` that say how its states went
    /// ([`STEP_EVENT_TYPES`]), in sequence order. Their payloads may lack
    /// what a step's view never shows: a run's blackboard and outputs.
    ///
    /// The default implementation reads the trail page by page.
    async fn find_step_events(
        &self,
        id: ExecutionId,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError> {
        const PAGE: usize = 500;
        let mut found = Vec::new();
        let mut offset = 0;
        loop {
            let events = self.find_events_by_execution(id, PAGE, offset).await?;
            let read = events.len();
            found.extend(events.into_iter().filter(|event| {
                event.sequence < LOCAL_SEQUENCE_START
                    && STEP_EVENT_TYPES.contains(&event.event_type.as_str())
            }));
            if read < PAGE {
                return Ok(found);
            }
            offset += read;
        }
    }

    /// Resolve the owning tenant for a workflow execution by its ID.
    ///
    /// Returns `None` if the execution does not exist. Used by the Temporal event listener
    /// to route events to the correct tenant scope without requiring a known tenant upfront.
    async fn find_tenant_id_by_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError>;

    /// The tenant's running workflow executions, each with the worker's
    /// latest event of its audit trail (the highest sequence number below
    /// [`LOCAL_SEQUENCE_START`]), or `None` before its first. A workflow
    /// execution's trail also holds rows the orchestrator stores itself (a
    /// workflow agent state's repository rows), from
    /// [`LOCAL_SEQUENCE_START`] on, above every Temporal history sequence;
    /// they are not the worker's and are passed over, so a gate posted after
    /// one is still the run's latest workflow event. Read-only.
    ///
    /// The default implementation reads each running execution's trail page
    /// by page; the Postgres repository answers in two queries.
    async fn find_running_with_latest_event_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<
        Vec<(
            crate::domain::workflow::WorkflowExecution,
            Option<crate::domain::workflow::WorkflowExecutionEventRecord>,
        )>,
        RepositoryError,
    > {
        const PAGE: usize = 500;
        let mut listed = Vec::new();
        for execution in self.find_active_for_tenant(tenant_id).await? {
            let mut latest: Option<crate::domain::workflow::WorkflowExecutionEventRecord> = None;
            let mut offset = 0;
            loop {
                let page = self
                    .find_events_by_execution(execution.id, PAGE, offset)
                    .await?;
                let read = page.len();
                for event in page {
                    if event.sequence >= LOCAL_SEQUENCE_START {
                        continue;
                    }
                    if latest
                        .as_ref()
                        .is_none_or(|held| event.sequence > held.sequence)
                    {
                        latest = Some(event);
                    }
                }
                if read < PAGE {
                    break;
                }
                offset += read;
            }
            listed.push((execution, latest));
        }
        Ok(listed)
    }

    /// A page of the tenant's workflow executions that `initiating_user_sub`
    /// started (with [`GatedRunsPage::workload_runs`], or that a workload
    /// did) and that posted at least one Human gate, running or ended,
    /// each with its gate trail: the events of [`GATE_TRAIL_EVENT_TYPES`],
    /// which open and close its gates, in sequence order. Read-only.
    ///
    /// Runs come newest gate first: by the time of their newest
    /// `HumanInputRequested` posted at or before `page.posted_until` (its
    /// payload's `timestamp`, else the row's time; a run with none is not
    /// listed), then by id, both descending; after `page.after`, at most
    /// `page.runs` of them. A run's gates are never newer than its
    /// [`GatedRun::newest_gate_at`] (to the microsecond), so a caller that
    /// holds enough gates newer than the last run's need read no further.
    ///
    /// What the gate list reads, and no more (AEGIS ADR-126, Status tracking
    /// of 2026-12-13): a run's blackboard, state outputs, input and final
    /// output may be left empty, and each event's payload is narrowed by
    /// [`narrow_gate_trail_payload`].
    ///
    /// The default implementation pages the tenant's executions and reads
    /// each one's trail; the Postgres repository answers in two queries.
    async fn find_gated_runs_for_initiator(
        &self,
        tenant_id: &TenantId,
        initiating_user_sub: &str,
        page: &GatedRunsPage,
    ) -> Result<Vec<GatedRun>, RepositoryError> {
        const PAGE: usize = 500;
        let mut runs = Vec::new();
        let mut offset = 0;
        loop {
            let executions = self
                .list_paginated_for_tenant(tenant_id, PAGE, offset)
                .await?;
            let read = executions.len();
            for execution in executions {
                let own = execution.initiating_user_sub.as_deref() == Some(initiating_user_sub);
                if !own && !(page.workload_runs && execution.workload_initiator.is_some()) {
                    continue;
                }
                let mut trail = Vec::new();
                let mut events_offset = 0;
                loop {
                    let events = self
                        .find_events_by_execution(execution.id, PAGE, events_offset)
                        .await?;
                    let events_read = events.len();
                    trail.extend(events.into_iter().filter(|event| {
                        GATE_TRAIL_EVENT_TYPES.contains(&event.event_type.as_str())
                    }));
                    if events_read < PAGE {
                        break;
                    }
                    events_offset += events_read;
                }
                let newest_gate_at = trail
                    .iter()
                    .filter(|event| event.event_type == GATE_POSTED_EVENT_TYPE)
                    .map(gate_posted_at)
                    .filter(|at| page.posted_until.is_none_or(|until| *at <= until))
                    .max();
                let Some(newest_gate_at) = newest_gate_at else {
                    continue;
                };
                if let Some((after_at, after_id)) = &page.after {
                    if (newest_gate_at, execution.id.0) >= (*after_at, after_id.0) {
                        continue;
                    }
                }
                trail.sort_by_key(|event| event.sequence);
                for event in trail.iter_mut() {
                    narrow_gate_trail_payload(&event.event_type, &mut event.payload);
                }
                runs.push(GatedRun {
                    execution,
                    workflow_name: None,
                    newest_gate_at,
                    trail,
                });
            }
            if read < PAGE {
                break;
            }
            offset += read;
        }
        runs.sort_by(|a, b| {
            (b.newest_gate_at, b.execution.id.0).cmp(&(a.newest_gate_at, a.execution.id.0))
        });
        if let Some(limit) = page.runs {
            runs.truncate(limit);
        }
        Ok(runs)
    }
}

/// The event type the worker posts a Human gate with.
pub const GATE_POSTED_EVENT_TYPE: &str = "HumanInputRequested";

/// The fields of a stored workflow event the gate list never reads, dropped
/// from a gate's post, a state exit and a run's failure in a gate trail:
/// each can carry a run's whole blackboard or output.
pub const GATE_TRAIL_DROPPED_FIELDS: [&str; 6] = [
    "final_blackboard",
    "final_output",
    "artifacts",
    "code_diff",
    "blackboard",
    "state_outputs",
];

/// The gate trail event types whose payload the gate list reads; the rest
/// are read only for their type and carry `{}`.
pub const GATE_TRAIL_READ_EVENT_TYPES: [&str; 3] = [
    GATE_POSTED_EVENT_TYPE,
    "WorkflowStateExited",
    "WorkflowExecutionFailed",
];

/// Which of a person's gated runs to read (see
/// [`WorkflowExecutionRepository::find_gated_runs_for_initiator`]).
#[derive(Debug, Clone, Default)]
pub struct GatedRunsPage {
    /// Only gates posted at or before this time count; none: every gate.
    pub posted_until: Option<chrono::DateTime<chrono::Utc>>,
    /// Only runs after this one (its newest counted gate's time and its id)
    /// in the order runs come in.
    pub after: Option<(chrono::DateTime<chrono::Utc>, ExecutionId)>,
    /// At most this many runs; none: every one.
    pub runs: Option<usize>,
    /// Also the runs of the tenant a workload started, for a person who
    /// answers their gates.
    pub workload_runs: bool,
}

/// A run with Human gates, as the gate list reads it.
#[derive(Debug, Clone)]
pub struct GatedRun {
    pub execution: crate::domain::workflow::WorkflowExecution,
    /// What the run names its workflow by, as
    /// [`WorkflowRepository::names_visible`] answers it, when the repository
    /// read it; none: look it up.
    pub workflow_name: Option<String>,
    /// The time of its newest gate counted by the page.
    pub newest_gate_at: chrono::DateTime<chrono::Utc>,
    /// Its gate trail, in sequence order.
    pub trail: Vec<crate::domain::workflow::WorkflowExecutionEventRecord>,
}

/// When a stored gate post was posted: its payload's `timestamp`, else the
/// row's time.
pub fn gate_posted_at(
    event: &crate::domain::workflow::WorkflowExecutionEventRecord,
) -> chrono::DateTime<chrono::Utc> {
    event
        .payload
        .get("timestamp")
        .and_then(serde_json::Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&chrono::Utc))
        .unwrap_or(event.recorded_at)
}

/// A gate trail event's payload as the gate list reads it (the Postgres
/// query does the same in SQL): `{}` for an event read only for its type;
/// else without [`GATE_TRAIL_DROPPED_FIELDS`], and a state exit's `output`
/// narrowed to a gate answer's fields (`response`, `feedback`, `timeout`,
/// `answered_by`) that are present and not null.
pub fn narrow_gate_trail_payload(event_type: &str, payload: &mut serde_json::Value) {
    /// A gate answer's fields: what is kept of a state exit's `output`.
    const GATE_ANSWER_FIELDS: [&str; 4] = ["response", "feedback", "timeout", "answered_by"];

    /// `jsonb_strip_nulls`: drops every object field whose value is null,
    /// at any depth.
    fn strip_nulls(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                fields.retain(|_, field| !field.is_null());
                fields.values_mut().for_each(strip_nulls);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip_nulls),
            _ => {}
        }
    }

    if !GATE_TRAIL_READ_EVENT_TYPES.contains(&event_type) {
        *payload = serde_json::json!({});
        return;
    }
    let Some(event) = payload.as_object_mut() else {
        return;
    };
    for field in GATE_TRAIL_DROPPED_FIELDS {
        event.remove(field);
    }
    if event_type == "WorkflowStateExited" {
        let output = event.get("output");
        let mut narrowed = serde_json::Map::new();
        for field in GATE_ANSWER_FIELDS {
            if let Some(value) = output.and_then(|output| output.get(field)) {
                narrowed.insert(field.to_string(), value.clone());
            }
        }
        let mut narrowed = serde_json::Value::Object(narrowed);
        strip_nulls(&mut narrowed);
        event.insert("output".to_string(), narrowed);
    }
}

/// The workflow event types that open and close a Human gate: the worker's
/// post of the gate, the state exit carrying its answer, the next state
/// entered, and the events that end a run.
pub const GATE_TRAIL_EVENT_TYPES: [&str; 7] = [
    "HumanInputRequested",
    "WorkflowStateExited",
    "WorkflowStateEntered",
    "WorkflowStateVisitLimitExceeded",
    "WorkflowExecutionCompleted",
    "WorkflowExecutionFailed",
    "WorkflowExecutionCancelled",
];

/// The events that say how a run's states went.
pub const STEP_EVENT_TYPES: [&str; 9] = [
    "WorkflowExecutionStarted",
    "WorkflowConcurrencyWaiting",
    "WorkflowStateEntered",
    "WorkflowStateExited",
    "HumanInputRequested",
    "SubworkflowTriggered",
    "WorkflowExecutionCompleted",
    "WorkflowExecutionFailed",
    "WorkflowExecutionCancelled",
];

/// The first sequence number an orchestrator process gives the events it
/// stores itself in an execution's audit trail (`ExecutionEventPersister`),
/// far above any Temporal history index, so the Temporal listener and the
/// persister write into the same `(execution_id, sequence_number)` space
/// without colliding. A workflow execution's row below it is the worker's.
pub const LOCAL_SEQUENCE_START: i64 = 1_000_000_000_000;

/// The volumes whose delete was started and not finished.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnfinishedDeletes {
    pub count: u64,
    /// How long ago the oldest was started; zero where there is none.
    pub oldest: std::time::Duration,
}

/// Repository interface for Volume aggregates
/// One repository per aggregate root (Infrastructure & Hosting Context)
#[async_trait]
pub trait VolumeRepository: Send + Sync {
    /// Save volume (create or update)
    async fn save(&self, volume: &Volume) -> Result<(), RepositoryError>;

    /// Find volume by ID
    async fn find_by_id(&self, id: VolumeId) -> Result<Option<Volume>, RepositoryError>;

    /// Find volumes by tenant
    async fn find_by_tenant(&self, tenant_id: TenantId) -> Result<Vec<Volume>, RepositoryError>;

    /// The volumes whose time has passed, for the clean-up. A store that holds
    /// the runs' records leaves out the volume of a workflow run that is on
    /// record and has not ended: nothing mounts it between two steps, and its
    /// run still needs it (aegis-architecture ITEM-652).
    async fn find_expired(&self) -> Result<Vec<Volume>, RepositoryError>;

    /// Up to `limit` volumes whose delete was started and not finished
    /// (`VolumeStatus::Deleting`), so that it is taken up again. A store that
    /// outlives no process holds none.
    async fn find_deleting(&self, _limit: i64) -> Result<Vec<Volume>, RepositoryError> {
        Ok(Vec::new())
    }

    /// How many volumes [`Self::find_deleting`] is about, a row that cannot be
    /// read included, and the age of the oldest delete.
    async fn unfinished_deletes(&self) -> Result<UnfinishedDeletes, RepositoryError> {
        Ok(UnfinishedDeletes::default())
    }

    /// Every volume a person owns, of all tenants, that can hold files: none
    /// being deleted, deleted or failed.
    async fn find_owned_by_people(&self) -> Result<Vec<Volume>, RepositoryError>;

    /// Find volumes by ownership pattern
    async fn find_by_ownership(
        &self,
        ownership: &VolumeOwnership,
    ) -> Result<Vec<Volume>, RepositoryError>;

    /// Delete volume by ID
    async fn delete(&self, id: VolumeId) -> Result<(), RepositoryError>;

    /// Find all volumes owned by a specific user within a tenant.
    ///
    /// Excludes volumes in `VolumeStatus::Deleting` and `VolumeStatus::Deleted`:
    /// a deleted volume never appears in user-facing queries (per ADR-079).
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> Result<Vec<Volume>, RepositoryError>;

    /// Count the volumes of a specific user within a tenant that count against
    /// their quota ([`Volume::counts_against_quota`]).
    ///
    /// Excludes the volumes `find_by_owner` excludes.
    async fn count_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> Result<u32, RepositoryError>;

    /// Sum allocated `size_limit_bytes` of the volumes
    /// [`Self::count_by_owner`] counts.
    ///
    /// This is the *allocation* sum (used for pre-create quota checks against
    /// the tier ceiling), NOT actual SeaweedFS consumption. For actual usage
    /// see `VolumeService::get_volume_usage` (BC-7 storage abstraction).
    async fn sum_allocated_size_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> Result<u64, RepositoryError>;
}

/// Repository interface for StorageEvent audit trail (ADR-036)
/// Persists file-level operations for forensic analysis
#[async_trait]
pub trait StorageEventRepository: Send + Sync {
    /// Save storage event to audit log
    async fn save(
        &self,
        event: &crate::domain::events::StorageEvent,
    ) -> Result<(), RepositoryError>;

    /// Save the storage event of a git step (a clone, fetch, commit, push or
    /// diff of a repository binding's volume), whose execution id names the
    /// step, not an execution: the step is its owner.
    async fn save_for_git_step(
        &self,
        event: &crate::domain::events::StorageEvent,
    ) -> Result<(), RepositoryError> {
        self.save(event).await
    }

    /// Save the storage event of a harness child (AEGIS ADR-172 D1), whose
    /// execution id names the child, no row of `executions`: the child is
    /// its owner.
    async fn save_for_harness(
        &self,
        event: &crate::domain::events::StorageEvent,
    ) -> Result<(), RepositoryError> {
        self.save(event).await
    }

    /// Find events by execution ID (ordered by timestamp descending)
    async fn find_by_execution(
        &self,
        execution_id: ExecutionId,
        limit: Option<usize>,
    ) -> Result<Vec<crate::domain::events::StorageEvent>, RepositoryError>;

    /// Find events by volume ID
    async fn find_by_volume(
        &self,
        volume_id: VolumeId,
        limit: Option<usize>,
    ) -> Result<Vec<crate::domain::events::StorageEvent>, RepositoryError>;

    /// The newest refused operations of every owner (a run, a git step, a
    /// harness child or a person), newest first: at most `per_owner` of any
    /// one owner and `limit` in all, so that each owner with a refusal has a
    /// place among them.
    async fn find_recent_violations(
        &self,
        per_owner: usize,
        limit: usize,
    ) -> Result<Vec<crate::domain::events::StorageEvent>, RepositoryError>;

    /// How many refused operations the audit log holds.
    async fn count_violations(&self) -> Result<u64, RepositoryError>;
}

/// Repository interface for Tenant aggregates (ADR-056)
#[async_trait]
pub trait TenantRepository: Send + Sync {
    /// Find a tenant by slug. A deleted one is not found.
    async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError>;

    /// The status of the tenant `slug`, a deleted one's included; `None` when
    /// there is no such tenant. What decides whether anything may act in it.
    async fn status_of(
        &self,
        slug: &TenantId,
    ) -> Result<Option<crate::domain::tenancy::TenantStatus>, RepositoryError> {
        Ok(self.find_by_slug(slug).await?.map(|tenant| tenant.status))
    }

    /// Find all active tenants
    async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError>;

    /// Insert a new tenant
    async fn insert(&self, tenant: &Tenant) -> Result<(), RepositoryError>;

    /// Update tenant status (active/suspended/deleted)
    async fn update_status(
        &self,
        slug: &TenantId,
        status: &crate::domain::tenancy::TenantStatus,
    ) -> Result<(), RepositoryError>;
}

/// Repository errors
#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    #[error("Entity not found: {0}")]
    NotFound(String),

    /// The write would be a second of something the database keeps unique.
    #[error("Already exists: {0}")]
    AlreadyExists(String),

    #[error("Database error: {0}")]
    Database(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("Unknown error: {0}")]
    Unknown(String),

    /// A cluster node's write found the execution owned by another process
    /// (ADR-152 D5.2): it was adopted, so this process stops it.
    #[error("Execution {0} is no longer owned by this node (fenced)")]
    Fenced(String),
}

impl From<sqlx::Error> for RepositoryError {
    fn from(err: sqlx::Error) -> Self {
        match err {
            sqlx::Error::RowNotFound => RepositoryError::NotFound("Row not found".to_string()),
            _ => RepositoryError::Database(err.to_string()),
        }
    }
}

impl From<serde_json::Error> for RepositoryError {
    fn from(err: serde_json::Error) -> Self {
        RepositoryError::Serialization(err.to_string())
    }
}

#[cfg(test)]
mod postgres_config_tests {
    #[test]
    fn postgres_config_debug_does_not_print_the_password() {
        let config = super::PostgresConfig {
            connection_string: "postgres://aegis:Mk7-postgres-config-marker@db.internal:5432/aegis"
                .into(),
        };
        let printed = format!("{config:?}");
        assert!(
            !printed.contains("Mk7-postgres-config-marker"),
            "PostgresConfig's Debug printed the password: {printed}"
        );
        assert!(
            printed.contains("db.internal"),
            "Debug lost the host: {printed}"
        );
    }
}
