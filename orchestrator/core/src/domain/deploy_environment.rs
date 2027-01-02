// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Deploy environments (Carbon Forge ADR-0217 D3.9; AEGIS ADR-164 V1)
//!
//! An environment is tenant data a workflow state names in its
//! `environment`: `staging`, `production`, or the tenant's own names. It
//! holds:
//!
//! - its reviewers, any one of whom lets a run in, and whether a run's own
//!   person may be that one;
//! - a wait timer, counted from the run's first arrival;
//! - what may deploy to it: the trunk, cuts or lanes of a Carbon tree;
//! - its scoped secrets: paths of the tenant's `secrets/` that only a state
//!   that entered it reads. The record holds paths, never a value.
//!
//! It is kept beside the workload identity registry (ADR-164 W1) and
//! changed only by the approval-gated `aegis.environment.*` tools, each
//! change written with one `admin_audit_log` row.
//!
//! A run enters an environment once: its [`EnvironmentEntry`] says when it
//! arrived, who let it in and when, and every state of the run naming the
//! environment stands on it. The entries that entered are the environment's
//! deployment history. A run that may have no environment (a proposed run,
//! Carbon Forge ADR-0217 D2.4; a run whose workload's token does not say
//! `deploy_environment: true`, ADR-0229 D1.3) is refused before any of it.

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::execution_token::{CARBON_PIPELINE_INPUT_KEY, CUT_PREPARED_EVENT};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{RegistryChange, RegistryStatus};
use crate::domain::workspace_secrets::SecretRef;

/// The `admin_audit_log.action` of a put.
pub const ENVIRONMENT_PUT_ACTION: &str = "environment.put";

/// The `admin_audit_log.action` of a delete.
pub const ENVIRONMENT_DELETED_ACTION: &str = "environment.deleted";

/// The most reviewers an environment names.
pub const MAX_REVIEWERS: usize = 10;

/// The longest wait timer, in minutes: 30 days.
pub const MAX_WAIT_MINUTES: u32 = 30 * 24 * 60;

/// The most `deploys_from` or `secret_paths` entries an environment names.
pub const MAX_ENVIRONMENT_ENTRIES: usize = 32;

/// `deploys_from`'s word for the trunk of a Carbon tree.
pub const FROM_TRUNK: &str = "trunk";

/// What `deploys_from` puts before a cut's glob.
pub const FROM_CUT: &str = "cut:";

/// What `deploys_from` puts before a lane's glob.
pub const FROM_LANE: &str = "lane:";

/// The refusal of a proposed run's state that names an environment.
pub const PROPOSED_RUN_HAS_NO_ENVIRONMENT: &str = "This run is a proposed change, and a proposed run is given no environment, so its state was not run.";

/// The refusal of a state that names an environment in a run that carries a
/// lane's code (Carbon Forge ADR-0217, Update of 2026-12-23, C1): such a run
/// enters none, also one whose `deploys_from` names its lane.
pub const LANE_RUN_HAS_NO_ENVIRONMENT: &str = "This run carries a lane's code, which has not been reviewed, and such a run is given no environment, so its state was not run. Deploy from the trunk or from a cut.";

/// The refusal of a state that names an environment in a run whose
/// workload's token does not say it may have one.
pub const RUN_HAS_NO_DEPLOY_ENVIRONMENT: &str = "This run was started without a deploy environment (an automatic run of a tree that has not cut over is given none), so its state was not run.";

/// The refusal of a state that names an environment in a run no workload
/// started: what it deploys from is its own input's word (aa ITEM-299).
pub const DIRECT_RUN_HAS_NO_ENVIRONMENT: &str = "This run was started directly and not by a Carbon Forge pipeline, so nothing verified what it deploys from. It is given no environment and its state was not run; start the pipeline in Carbon Forge.";

/// An environment as a put gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentSpec {
    /// The name a state's `environment` gives, unique in the tenant.
    pub name: String,
    /// The people any one of whom lets a run in, each by their user id.
    /// Empty: no one is asked.
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Whether the person who started a run may not be its reviewer.
    #[serde(default)]
    pub prevent_self_review: bool,
    /// How long a run waits from its first arrival, in minutes.
    #[serde(default)]
    pub wait_minutes: u32,
    /// What may deploy to it: `trunk`, `cut:<glob>` and `lane:<glob>`, a
    /// `*` matching any characters.
    pub deploys_from: Vec<String>,
    /// Paths of the tenant's `secrets/`, each with everything under it,
    /// that only a state that entered this environment reads.
    #[serde(default)]
    pub secret_paths: Vec<String>,
    #[serde(default)]
    pub status: RegistryStatus,
}

/// A stored environment. Its `revision` starts at 1 and moves on every put.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvironmentRecord {
    pub id: Uuid,
    pub tenant_id: TenantId,
    #[serde(flatten)]
    pub spec: EnvironmentSpec,
    pub revision: i64,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Whether `name` is 1 to 64 letters, digits, '-', '_' or '.'.
pub fn is_environment_name(name: &str) -> bool {
    crate::domain::workflow::is_step_file_name(name, 64)
}

/// Whether `text` matches `glob`, in which `*` stands for any characters
/// and every other character for itself.
fn glob_matches(glob: &str, text: &str) -> bool {
    let mut parts = glob.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(last)
}

/// What a run deploys from, as its `carbon_pipeline` input says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOrigin {
    Trunk,
    Cut(String),
    Lane(String),
    /// A release of a tree, by its number. It can hold fixes that are not on
    /// the trunk, so it is never taken for the trunk's, and no word of
    /// `deploys_from` names one.
    Release(String),
    /// A cut that is prepared and not taken.
    Candidate,
    /// A run of no Carbon tree.
    NoTree,
}

impl RunOrigin {
    /// The origin of the run whose input is `input`. A lane is read first,
    /// so a run that names a lane is never taken for the trunk's.
    pub fn of_input(input: &Value) -> Self {
        let Some(pipeline) = input.get(CARBON_PIPELINE_INPUT_KEY) else {
            return Self::NoTree;
        };
        let text = |key: &str| {
            pipeline
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        if let Some(lane) = text("lane") {
            return Self::Lane(lane.to_string());
        }
        if text("event") == Some(CUT_PREPARED_EVENT) {
            return Self::Candidate;
        }
        if let Some(release) = pipeline.get("release").filter(|release| !release.is_null()) {
            return Self::Release(release.to_string());
        }
        if let Some(cut) = text("cut") {
            return Self::Cut(cut.to_string());
        }
        if text("tree").is_some() {
            return Self::Trunk;
        }
        Self::NoTree
    }
}

impl std::fmt::Display for RunOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Trunk => write!(f, "the trunk"),
            Self::Cut(cut) => write!(f, "the cut {cut:?}"),
            Self::Lane(lane) => write!(f, "the lane {lane:?}"),
            Self::Release(release) => write!(f, "the release {release}"),
            Self::Candidate => write!(f, "a cut that is not taken"),
            Self::NoTree => write!(f, "no Carbon tree"),
        }
    }
}

impl EnvironmentSpec {
    /// Whether a run from `origin` may deploy to it.
    pub fn admits(&self, origin: &RunOrigin) -> bool {
        self.deploys_from.iter().any(|from| match origin {
            RunOrigin::Trunk => from == FROM_TRUNK,
            RunOrigin::Cut(cut) => from
                .strip_prefix(FROM_CUT)
                .is_some_and(|glob| glob_matches(glob, cut)),
            RunOrigin::Lane(lane) => from
                .strip_prefix(FROM_LANE)
                .is_some_and(|glob| glob_matches(glob, lane)),
            RunOrigin::Release(_) | RunOrigin::Candidate | RunOrigin::NoTree => false,
        })
    }

    /// Whether the secret path `path` is one of its scoped paths or under
    /// one.
    pub fn scopes(&self, path: &str) -> bool {
        self.secret_paths.iter().any(|scoped| {
            path.strip_prefix(scoped.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    }
}

/// The rules an environment meets when it is put.
pub fn validate_environment(spec: &EnvironmentSpec) -> Result<(), String> {
    if !is_environment_name(&spec.name) {
        return Err(format!(
            "`name` {:?} must be 1 to 64 letters, digits, '-', '_' or '.'",
            spec.name
        ));
    }
    if spec.reviewers.len() > MAX_REVIEWERS {
        return Err(format!("`reviewers` names at most {MAX_REVIEWERS} people"));
    }
    let distinct: BTreeSet<&str> = spec.reviewers.iter().map(String::as_str).collect();
    if distinct.len() != spec.reviewers.len() || distinct.iter().any(|r| r.trim().is_empty()) {
        return Err("`reviewers` names each person once, by their user id".to_string());
    }
    if spec.prevent_self_review && spec.reviewers.is_empty() {
        return Err("`prevent_self_review` needs `reviewers`".to_string());
    }
    if spec.wait_minutes > MAX_WAIT_MINUTES {
        return Err(format!(
            "`wait_minutes` is at most {MAX_WAIT_MINUTES} (30 days)"
        ));
    }
    if spec.deploys_from.is_empty() || spec.deploys_from.len() > MAX_ENVIRONMENT_ENTRIES {
        return Err(format!(
            "`deploys_from` names 1 to {MAX_ENVIRONMENT_ENTRIES} of: trunk, cut:<glob>, lane:<glob>"
        ));
    }
    for from in &spec.deploys_from {
        let globbed = from
            .strip_prefix(FROM_CUT)
            .or_else(|| from.strip_prefix(FROM_LANE));
        if from != FROM_TRUNK && !globbed.is_some_and(|glob| !glob.is_empty()) {
            return Err(format!(
                "`deploys_from` {from:?} is none of: trunk, cut:<glob>, lane:<glob>"
            ));
        }
    }
    if spec.secret_paths.len() > MAX_ENVIRONMENT_ENTRIES {
        return Err(format!(
            "`secret_paths` names at most {MAX_ENVIRONMENT_ENTRIES} paths"
        ));
    }
    for path in &spec.secret_paths {
        if path.contains('#')
            || path.starts_with('/')
            || SecretRef::parse(&format!("{path}#field")).is_none()
        {
            return Err(format!(
                "`secret_paths` {path:?} is no path inside the workspace's secrets; give it with no leading '/' and no field"
            ));
        }
    }
    Ok(())
}

/// Why the secret at `path` is not read by a state that entered `entered`
/// (`None`: a state that names no environment), or `None` when it may be:
/// a path one or more of `environments` scope is read only in one of them.
/// A disabled environment still scopes its paths.
pub fn scope_refusal(
    environments: &[EnvironmentRecord],
    entered: Option<&str>,
    path: &str,
) -> Option<String> {
    let scoping: Vec<&str> = environments
        .iter()
        .filter(|e| e.spec.scopes(path))
        .map(|e| e.spec.name.as_str())
        .collect();
    if scoping.is_empty() || entered.is_some_and(|name| scoping.contains(&name)) {
        return None;
    }
    Some(format!(
        "the secret path {path:?} is read only in the environment {}, and this state is not in it, so the step was not run",
        scoping.join(" or ")
    ))
}

/// Why `user_sub` may not let in the run a review card asks about, or
/// `None` when they may. `card` is the card's arguments, as the gate stored
/// them; `starter` is the person who started the run, `None` for a
/// workload's run, whose person, if its token named one, the card carries as
/// `started_by.person`.
pub fn review_refusal(card: &Value, starter: Option<&str>, user_sub: &str) -> Option<String> {
    let environment = card
        .get("environment")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reviews = card
        .get("reviewers")
        .and_then(Value::as_array)
        .is_some_and(|reviewers| reviewers.iter().any(|r| r.as_str() == Some(user_sub)));
    if !reviews {
        return Some(format!(
            "Only a reviewer of the environment {environment:?} answers this."
        ));
    }
    // A card that does not say is read as preventing it.
    let prevented = card
        .get("prevent_self_review")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let named = card.pointer("/started_by/person").and_then(Value::as_str);
    if prevented && (starter == Some(user_sub) || named == Some(user_sub)) {
        return Some(format!(
            "The environment {environment:?} does not let the person who started a run review it."
        ));
    }
    None
}

/// Where a run stands at an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    /// It waits for its reviewer or its timer.
    Waiting,
    /// It was let in.
    Entered,
    /// It was refused, for the rest of the run.
    Refused,
}

impl EntryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Entered => "entered",
            Self::Refused => "refused",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "waiting" => Some(Self::Waiting),
            "entered" => Some(Self::Entered),
            "refused" => Some(Self::Refused),
            _ => None,
        }
    }
}

/// A run's one entry to an environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvironmentEntry {
    pub tenant_id: TenantId,
    pub execution_id: Uuid,
    pub environment: String,
    /// The environment as it stood at the run's arrival.
    pub environment_id: Uuid,
    pub revision: i64,
    /// The first of the run's states to arrive.
    pub state_name: String,
    pub requested_at: DateTime<Utc>,
    /// When its wait timer ends.
    pub ready_at: DateTime<Utc>,
    /// The review card, once raised.
    pub approval_id: Option<Uuid>,
    pub status: EntryStatus,
    /// The reviewer who let it in.
    pub reviewed_by: Option<String>,
    pub settled_at: Option<DateTime<Utc>>,
}

impl EnvironmentEntry {
    /// The entry of `run`, arriving at `environment` at `now` by `state`.
    pub fn arriving(
        environment: &EnvironmentRecord,
        run: Uuid,
        state: &str,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            tenant_id: environment.tenant_id.clone(),
            execution_id: run,
            environment: environment.spec.name.clone(),
            environment_id: environment.id,
            revision: environment.revision,
            state_name: state.to_string(),
            requested_at: now,
            ready_at: now + Duration::minutes(i64::from(environment.spec.wait_minutes)),
            approval_id: None,
            status: EntryStatus::Waiting,
            reviewed_by: None,
            settled_at: None,
        }
    }
}

/// How long an arrival may hold the raising of its review card before
/// another of the run's states takes it over.
pub const CARD_CLAIM_SECONDS: i64 = 60;

/// `admin_audit_log.target_resource` of an environment's rows.
pub fn environment_target(id: Uuid) -> String {
    format!("environment:{id}")
}

/// One `admin_audit_log` row as a change writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct EnvironmentAuditRow {
    pub actor_id: String,
    pub action: &'static str,
    pub target_resource: String,
    pub before_state: Option<Value>,
    pub after_state: Option<Value>,
}

impl EnvironmentAuditRow {
    /// The row of `change`, made by `actor`, as `action`.
    pub fn of(
        actor: &str,
        action: &'static str,
        change: &RegistryChange<EnvironmentRecord>,
    ) -> Self {
        let state = |record: &Option<EnvironmentRecord>| {
            record.as_ref().and_then(|r| serde_json::to_value(r).ok())
        };
        let id = change
            .after
            .as_ref()
            .or(change.before.as_ref())
            .map(|e| e.id)
            .unwrap_or_default();
        Self {
            actor_id: actor.to_string(),
            action,
            target_resource: environment_target(id),
            before_state: state(&change.before),
            after_state: state(&change.after),
        }
    }
}

/// Where environments and the runs' entries are kept. Every change of an
/// environment appends its [`EnvironmentAuditRow`] in one transaction.
#[async_trait]
pub trait EnvironmentRepository: Send + Sync {
    /// The tenant's environments, by name.
    async fn list(&self, tenant: &TenantId) -> Result<Vec<EnvironmentRecord>, RepositoryError>;

    /// The tenant's environment `name`.
    async fn find(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<EnvironmentRecord>, RepositoryError>;

    /// Create the environment `spec.name` at revision 1, or replace it and
    /// move its revision on by one, as `actor`.
    async fn put(
        &self,
        tenant: &TenantId,
        spec: &EnvironmentSpec,
        actor: &str,
    ) -> Result<RegistryChange<EnvironmentRecord>, RepositoryError>;

    /// Delete the environment `name`, as `actor`; `None` when there was
    /// none. Its history is kept.
    async fn delete(
        &self,
        tenant: &TenantId,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<EnvironmentRecord>>, RepositoryError>;

    /// Record `arriving`, unless its run already has an entry to its
    /// environment. Answers the entry as it stands, and whether this caller
    /// raises its review card: it made the entry, or the one who made it
    /// raised none for [`CARD_CLAIM_SECONDS`].
    async fn arrive(
        &self,
        arriving: &EnvironmentEntry,
    ) -> Result<(EnvironmentEntry, bool), RepositoryError>;

    /// The run's entry to `environment`.
    async fn entry(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
    ) -> Result<Option<EnvironmentEntry>, RepositoryError>;

    /// Record the review card of the run's waiting entry.
    async fn card_raised(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
        approval: Uuid,
    ) -> Result<(), RepositoryError>;

    /// Settle the run's waiting entry as `status`; an entry already settled
    /// is unchanged. Answers it as it then stands.
    async fn settle(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
        status: EntryStatus,
        reviewed_by: Option<&str>,
    ) -> Result<Option<EnvironmentEntry>, RepositoryError>;

    /// The runs that entered `environment`, the latest first, at most
    /// `limit`: its deployment history.
    async fn history(
        &self,
        tenant: &TenantId,
        environment: &str,
        limit: i64,
    ) -> Result<Vec<EnvironmentEntry>, RepositoryError>;
}

/// The environments in process: for tests and for a node with no database.
#[derive(Default)]
pub struct InMemoryEnvironmentRepository {
    state: parking_lot::Mutex<InMemoryState>,
}

#[derive(Default)]
struct InMemoryState {
    environments: Vec<EnvironmentRecord>,
    entries: Vec<(EnvironmentEntry, DateTime<Utc>)>,
    audit: Vec<EnvironmentAuditRow>,
}

impl InMemoryEnvironmentRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every audit row written, oldest first.
    pub fn audit_rows(&self) -> Vec<EnvironmentAuditRow> {
        self.state.lock().audit.clone()
    }
}

fn is_entry_of(entry: &EnvironmentEntry, tenant: &TenantId, run: Uuid, environment: &str) -> bool {
    &entry.tenant_id == tenant && entry.execution_id == run && entry.environment == environment
}

#[async_trait]
impl EnvironmentRepository for InMemoryEnvironmentRepository {
    async fn list(&self, tenant: &TenantId) -> Result<Vec<EnvironmentRecord>, RepositoryError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .environments
            .iter()
            .filter(|e| &e.tenant_id == tenant)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        Ok(out)
    }

    async fn find(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<EnvironmentRecord>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .environments
            .iter()
            .find(|e| &e.tenant_id == tenant && e.spec.name == name)
            .cloned())
    }

    async fn put(
        &self,
        tenant: &TenantId,
        spec: &EnvironmentSpec,
        actor: &str,
    ) -> Result<RegistryChange<EnvironmentRecord>, RepositoryError> {
        let mut state = self.state.lock();
        let now = Utc::now();
        let at = state
            .environments
            .iter()
            .position(|e| &e.tenant_id == tenant && e.spec.name == spec.name);
        let before = at.map(|i| state.environments[i].clone());
        let after = match &before {
            Some(old) => EnvironmentRecord {
                spec: spec.clone(),
                revision: old.revision + 1,
                updated_at: now,
                ..old.clone()
            },
            None => EnvironmentRecord {
                id: Uuid::new_v4(),
                tenant_id: tenant.clone(),
                spec: spec.clone(),
                revision: 1,
                created_by: actor.to_string(),
                created_at: now,
                updated_at: now,
            },
        };
        match at {
            Some(i) => state.environments[i] = after.clone(),
            None => state.environments.push(after.clone()),
        }
        let change = RegistryChange {
            before,
            after: Some(after),
        };
        state.audit.push(EnvironmentAuditRow::of(
            actor,
            ENVIRONMENT_PUT_ACTION,
            &change,
        ));
        Ok(change)
    }

    async fn delete(
        &self,
        tenant: &TenantId,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<EnvironmentRecord>>, RepositoryError> {
        let mut state = self.state.lock();
        let Some(at) = state
            .environments
            .iter()
            .position(|e| &e.tenant_id == tenant && e.spec.name == name)
        else {
            return Ok(None);
        };
        let before = state.environments.remove(at);
        let change = RegistryChange {
            before: Some(before),
            after: None,
        };
        state.audit.push(EnvironmentAuditRow::of(
            actor,
            ENVIRONMENT_DELETED_ACTION,
            &change,
        ));
        Ok(Some(change))
    }

    async fn arrive(
        &self,
        arriving: &EnvironmentEntry,
    ) -> Result<(EnvironmentEntry, bool), RepositoryError> {
        let mut state = self.state.lock();
        let now = Utc::now();
        let found = state.entries.iter_mut().find(|(e, _)| {
            is_entry_of(
                e,
                &arriving.tenant_id,
                arriving.execution_id,
                &arriving.environment,
            )
        });
        if let Some((entry, claimed_at)) = found {
            let raises = entry.status == EntryStatus::Waiting
                && entry.approval_id.is_none()
                && now - *claimed_at >= Duration::seconds(CARD_CLAIM_SECONDS);
            if raises {
                *claimed_at = now;
            }
            return Ok((entry.clone(), raises));
        }
        state.entries.push((arriving.clone(), now));
        Ok((arriving.clone(), true))
    }

    async fn entry(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
    ) -> Result<Option<EnvironmentEntry>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .entries
            .iter()
            .find(|(e, _)| is_entry_of(e, tenant, run, environment))
            .map(|(e, _)| e.clone()))
    }

    async fn card_raised(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
        approval: Uuid,
    ) -> Result<(), RepositoryError> {
        for (entry, _) in self.state.lock().entries.iter_mut() {
            if is_entry_of(entry, tenant, run, environment) && entry.status == EntryStatus::Waiting
            {
                entry.approval_id = Some(approval);
            }
        }
        Ok(())
    }

    async fn settle(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
        status: EntryStatus,
        reviewed_by: Option<&str>,
    ) -> Result<Option<EnvironmentEntry>, RepositoryError> {
        let mut state = self.state.lock();
        let found = state
            .entries
            .iter_mut()
            .find(|(e, _)| is_entry_of(e, tenant, run, environment));
        let Some((entry, _)) = found else {
            return Ok(None);
        };
        if entry.status == EntryStatus::Waiting {
            entry.status = status;
            entry.reviewed_by = reviewed_by.map(str::to_string);
            entry.settled_at = Some(Utc::now());
        }
        Ok(Some(entry.clone()))
    }

    async fn history(
        &self,
        tenant: &TenantId,
        environment: &str,
        limit: i64,
    ) -> Result<Vec<EnvironmentEntry>, RepositoryError> {
        let mut out: Vec<EnvironmentEntry> = self
            .state
            .lock()
            .entries
            .iter()
            .map(|(e, _)| e)
            .filter(|e| {
                &e.tenant_id == tenant
                    && e.environment == environment
                    && e.status == EntryStatus::Entered
            })
            .cloned()
            .collect();
        out.sort_by_key(|e| std::cmp::Reverse(e.settled_at));
        out.truncate(usize::try_from(limit).unwrap_or_default());
        Ok(out)
    }
}

#[cfg(test)]
#[path = "deploy_environment_tests.rs"]
mod tests;
