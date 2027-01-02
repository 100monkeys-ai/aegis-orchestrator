// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Which edge host runs a run's containers (ADR-117, Updates of 2026-12-23
//! and 2026-12-30; DEC-117 clauses 10 and 16; zaru ITEM-907).
//!
//! A machine takes the runs of its own workspace, personal or team, once it
//! is registered for builds and while its owner has not turned that off. A
//! run whose machines are all off or busy waits for one; a run with no such
//! machine is refused. A run for an edge host is run hosted instead only where
//! its pipeline allows that, and only while it has no machine: at once when
//! none fits or its files may be a fork's, and otherwise once none that fits
//! has been connected for [`HOSTED_AFTER`] (Update of 2027-01-02).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::time::Instant;
use uuid::Uuid;

use super::run_services::services_refusal;
use crate::domain::edge::{
    EdgeDaemon, EdgeDaemonRepository, EdgeGroup, EdgeGroupRepository, Enrolment, EDGE_RUNNER_TOOL,
};
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::run_start::{RunStarts, StartPhase};
use crate::domain::runner_choice::{named_machine, run_on, RunsOn};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::domain::workflow::Workflow;
use crate::infrastructure::edge::edge_runs::EdgeRuns;
use crate::infrastructure::edge::EdgeConnectionRegistry;

/// How long a run waits for a machine that is off or busy.
pub const WAITS_AT_MOST: Duration = Duration::from_secs(24 * 3600);
/// How long no machine that fits a run may have been connected before our
/// servers take it over, where its pipeline allows that.
pub const HOSTED_AFTER: Duration = Duration::from_secs(5 * 60);
/// How often a waiting run looks for a free machine.
pub const LOOK_EVERY: Duration = Duration::from_secs(5);
/// At how many of these looks it reads its own record and its workspace's
/// machines once.
pub const LOOKS_BEFORE_READING_AGAIN: u32 = 6;
/// How many runs of a workspace wait on one server. Each keeps its input in
/// memory and asks the database now and then.
pub const WAITING_AT_MOST: usize = 50;
/// How the refusal of a start ends.
pub const NOT_STARTED: &str = "nothing was started, and it is not run hosted instead";

/// Where the record of a run on an edge host names the member of the cluster
/// that holds it: the run's stream ends there, so its steps go there. Core
/// writes it; a caller's is taken out.
pub const EDGE_RUN_MEMBER_INPUT_KEY: &str = "edge_run_member";

/// Where the record of a run for a runner that was started on our servers
/// says so, as `{since, sentence}`. Its steps are given room there for this
/// alone. Core writes it; a caller's is taken out.
pub const HOSTED_INSTEAD_INPUT_KEY: &str = "edge_run_hosted_instead";

/// Why a run is on our servers whose machines were all off for
/// [`HOSTED_AFTER`].
pub const NONE_CONNECTED: &str = "None was connected for five minutes";

/// What the record of a run for `on` says when our servers take it at `now`
/// because of `why`, a sentence without its end.
pub fn say_hosted_instead(on: &RunsOn, why: &str, now: DateTime<Utc>) -> serde_json::Value {
    let sentence = format!(
        "This run is for {}. {why}, so it was started on our servers, as its pipeline allows.",
        on.said()
    );
    serde_json::json!({ "since": now.to_rfc3339(), "sentence": sentence })
}

/// Since when and why the run of `input` is on our servers though it was for
/// a runner; `None` for any other run.
pub fn hosted_instead(input: &serde_json::Value) -> Option<&serde_json::Value> {
    let said = input.get(HOSTED_INSTEAD_INPUT_KEY);
    said.filter(|said| said.is_object())
}

/// What a server needs to place a run on an edge host.
pub struct RunPlaces {
    pub runners: EdgeRunners,
    /// The runs on edge hosts that this server holds.
    pub runs: Arc<EdgeRuns>,
    /// This server, as the other members of its cluster know it.
    pub member: NodeId,
}

/// Why there is no machine for a run, in a sentence without its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoRunner {
    /// None of the workspace's machines may run it. Our servers may, where the
    /// run's pipeline allows that.
    NoneFits(String),
    /// What the run names is set up wrongly, which a person mends.
    Refused(String),
    /// The machines could not be read; another look may find one.
    Unread(String),
}

impl NoRunner {
    pub fn why(self) -> String {
        match self {
            Self::NoneFits(why) | Self::Refused(why) | Self::Unread(why) => why,
        }
    }
}

/// Whether the host itself says that it runs containers.
fn runs_containers(edge: &EdgeDaemon) -> bool {
    let tools = &edge.capabilities.local_tools;
    tools.iter().any(|tool| tool == EDGE_RUNNER_TOOL)
}

fn unread(what: &str, e: impl std::fmt::Display) -> NoRunner {
    tracing::error!(error = %e, what, "the edge hosts a run may be placed on could not be read");
    NoRunner::Unread(format!("{what} could not be read"))
}

/// The edge hosts that run containers for their own tenant's runs.
#[derive(Clone)]
pub struct EdgeRunners {
    edges: Arc<dyn EdgeDaemonRepository>,
    groups: Arc<dyn EdgeGroupRepository>,
    streams: EdgeConnectionRegistry,
    /// How many runs of each workspace wait here.
    waiting: Arc<Mutex<HashMap<TenantId, usize>>>,
    /// When a waiting run last asked for each machine.
    asked: Arc<Mutex<HashMap<NodeId, Instant>>>,
}

/// The place of a run among those of its workspace that wait, until dropped.
pub struct WaitingPlace {
    waiting: Arc<Mutex<HashMap<TenantId, usize>>>,
    tenant: TenantId,
}

impl Drop for WaitingPlace {
    fn drop(&mut self) {
        let mut waiting = self.waiting.lock();
        if let Some(runs) = waiting.get_mut(&self.tenant) {
            *runs -= 1;
            if *runs == 0 {
                waiting.remove(&self.tenant);
            }
        }
    }
}

impl EdgeRunners {
    pub fn new(
        edges: Arc<dyn EdgeDaemonRepository>,
        groups: Arc<dyn EdgeGroupRepository>,
        streams: EdgeConnectionRegistry,
    ) -> Self {
        Self {
            edges,
            groups,
            streams,
            waiting: Arc::default(),
            asked: Arc::default(),
        }
    }

    /// A place among the runs of `tenant` that wait here, or `None` when
    /// [`WAITING_AT_MOST`] have one.
    pub fn place_to_wait(&self, tenant: &TenantId) -> Option<WaitingPlace> {
        let mut waiting = self.waiting.lock();
        let runs = waiting.get(tenant).copied().unwrap_or_default();
        if runs >= WAITING_AT_MOST {
            return None;
        }
        waiting.insert(tenant.clone(), runs + 1);
        Some(WaitingPlace {
            waiting: self.waiting.clone(),
            tenant: tenant.clone(),
        })
    }

    /// The machines of `found` that are on and that no waiting run has asked
    /// for within [`LOOK_EVERY`]; the caller asks for them now.
    pub fn to_ask_for(&self, found: &[Enrolment]) -> Vec<Enrolment> {
        let now = Instant::now();
        let mut asked = self.asked.lock();
        asked.retain(|_, at| now.duration_since(*at) < LOOK_EVERY);
        let free = found.iter().filter(|edge| {
            let on = self.streams.is_connected(&edge.node_id);
            on && !asked.contains_key(&edge.node_id)
        });
        let free: Vec<Enrolment> = free.cloned().collect();
        asked.extend(free.iter().map(|edge| (edge.node_id, now)));
        free
    }

    /// Why a run of `tenant` may not be placed on edge host `node`, in a
    /// sentence, or `None` when it may, also while the host is off.
    pub async fn refusal(&self, tenant: &TenantId, node: NodeId) -> Option<String> {
        let why = self.runner(tenant, node).await.err()?.why();
        Some(format!("{why}; {NOT_STARTED}"))
    }

    /// The edge host `node` of `tenant`, when it takes the tenant's runs.
    async fn runner(&self, tenant: &TenantId, node: NodeId) -> Result<EdgeDaemon, NoRunner> {
        let edge = self.edges.get(&node).await;
        let edge = edge.map_err(|e| unread(&format!("Edge host {node}"), e))?;
        // Another tenant's host is answered as one that does not exist.
        let edge = edge
            .filter(|edge| edge.tenant_id == *tenant)
            .ok_or_else(|| NoRunner::NoneFits(format!("{node} is not an edge host of yours")))?;
        match self.why_not(&edge).await? {
            Some(why) => Err(NoRunner::NoneFits(why)),
            None => Ok(edge),
        }
    }

    /// Why `edge` takes no run of its own tenant.
    async fn why_not(&self, edge: &EdgeDaemon) -> Result<Option<String>, NoRunner> {
        let node = edge.node_id;
        if !runs_containers(edge) {
            return Ok(Some(format!(
                "Edge host {node} does not run containers: its owner sets `cluster.edge.runner: true` in the host's own configuration, with Podman or Docker working and an `aegis` that knows the setting"
            )));
        }
        let registered = self.edges.runs_builds(&node).await;
        let registered = registered.map_err(|e| unread(&format!("Edge host {node}"), e))?;
        Ok((!registered).then(|| {
            format!(
                "Edge host {node} is not registered for builds: enrol it with a token made with \"Runs builds\""
            )
        }))
    }

    /// The edge group `name` of `tenant`, when it is one for runs: its
    /// workspace chose the members, by tag or one by one. Another tenant's is
    /// answered as one that does not exist.
    async fn group(&self, tenant: &TenantId, name: &str) -> Result<EdgeGroup, NoRunner> {
        let group = self.groups.get_by_name(tenant, name).await;
        let group = group.map_err(|e| unread(&format!("The edge group {name:?}"), e))?;
        let group = group.ok_or_else(|| {
            NoRunner::NoneFits(format!("This workspace has no edge group named {name:?}"))
        })?;
        if group.selector.by_tools_or_labels() {
            return Err(NoRunner::Refused(format!(
                "The edge group {name:?} selects its machines by tools or labels, which a group for builds must not: take them out, and choose its machines by tags or pinned members"
            )));
        }
        if !group.selector.requires_a_tag() && group.pinned_members.is_empty() {
            return Err(NoRunner::Refused(format!(
                "The edge group {name:?} names no tag and pins no machine, and a group for builds needs one of them: add a tag that its machines were enrolled with, or pin the machines"
            )));
        }
        Ok(group)
    }

    /// Whether one of `found` is connected now, busy or not.
    pub fn any_on(&self, found: &[Enrolment]) -> bool {
        found
            .iter()
            .any(|edge| self.streams.is_connected(&edge.node_id))
    }

    /// The machines of `tenant` that may run `workflow`, whose steps are for
    /// `on`, whether or not each is on and free now; never none.
    pub async fn matching(
        &self,
        tenant: &TenantId,
        workflow: &Workflow,
        on: &RunsOn,
    ) -> Result<Vec<Enrolment>, NoRunner> {
        let group = match &on.group {
            Some(name) => Some(self.group(tenant, name).await?),
            None => None,
        };
        let fits = |edge: &EdgeDaemon| {
            let tags = &edge.capabilities.tags;
            on.labels.iter().all(|label| tags.contains(label))
                && group.as_ref().is_none_or(|group| group.has_for_runs(edge))
        };
        let mut runners = Vec::new();
        match on.node {
            Some(node) => {
                let edge = self.runner(tenant, NodeId(node)).await?;
                runners.extend(fits(&edge).then_some(edge));
            }
            None => {
                let unread = |e| unread("The workspace's edge hosts", e);
                let edges = self.edges.list_by_tenant(tenant).await;
                let edges = edges.map_err(unread)?;
                let registered = self.edges.registered_for_builds(tenant).await;
                let registered = registered.map_err(unread)?;
                runners.extend(edges.into_iter().filter(|edge| {
                    fits(edge) && runs_containers(edge) && registered.contains(&edge.node_id)
                }));
            }
        }
        let mut found = Vec::new();
        let mut why = None;
        for edge in runners {
            match services_refusal(workflow, &edge.capabilities) {
                None => found.push(edge.enrolment()),
                Some(refusal) => {
                    // Each caller says in its own words that nothing ran.
                    let refusal = refusal.trim_end_matches("; nothing was started");
                    why.get_or_insert_with(|| refusal.to_string());
                }
            }
        }
        if !found.is_empty() {
            return Ok(found);
        }
        Err(NoRunner::NoneFits(why.unwrap_or_else(|| {
            format!(
                "No machine of this workspace is registered for builds as {}",
                on.said()
            )
        })))
    }

    /// Whether `edge`, which a run for `on` has taken, may still run
    /// `workflow`: under the same enrolment, and in the group as it is now.
    pub async fn may_still_run(
        &self,
        tenant: &TenantId,
        workflow: &Workflow,
        on: &RunsOn,
        edge: &Enrolment,
    ) -> Result<(), NoRunner> {
        if self.matching(tenant, workflow, on).await?.contains(edge) {
            return Ok(());
        }
        Err(NoRunner::Refused(format!(
            "Edge host {}, which this run had taken, is no longer one it may run on",
            edge.node_id
        )))
    }

    /// Give `run` the first machine of `found` that is on and free, or none.
    pub async fn claim(
        &self,
        runs: &dyn WorkflowExecutionRepository,
        tenant: &TenantId,
        run: ExecutionId,
        found: &[Enrolment],
    ) -> Result<Option<Enrolment>, RepositoryError> {
        for edge in found {
            if self.streams.is_connected(&edge.node_id)
                && runs.claim_edge_host(tenant, run, edge.node_id.0).await?
            {
                return Ok(Some(edge.clone()));
            }
        }
        Ok(None)
    }

    /// What a run for `on` waits for, while `found` are its machines.
    fn waits(&self, on: &RunsOn, found: &[Enrolment]) -> String {
        let why = if self.any_on(found) {
            "busy with another run"
        } else {
            "off"
        };
        let or_hosted = if on.or_hosted {
            ", and starts on our servers once no such machine was connected for five minutes"
        } else {
            ""
        };
        format!(
            "This run waits for {}, which is {why}. It waits for 24 hours at most{or_hosted}.",
            on.said()
        )
    }
}

/// The runs that wait for a runner, as a run's status says it.
pub struct WaitingRuns {
    pub starts: Arc<dyn RunStarts>,
    pub executions: Arc<dyn WorkflowExecutionRepository>,
    pub workflows: Arc<dyn WorkflowRepository>,
    pub runners: EdgeRunners,
}

impl WaitingRuns {
    /// `{since, sentence}` while `run` waits for its runner, else `None`.
    pub async fn of(&self, tenant: &TenantId, run: Uuid) -> Option<serde_json::Value> {
        let found = self.waiting(tenant, run).await;
        found.unwrap_or_else(|error| {
            tracing::warn!(execution_id = %run, %error, "what a run waits for could not be read");
            None
        })
    }

    async fn waiting(
        &self,
        tenant: &TenantId,
        run: Uuid,
    ) -> Result<Option<serde_json::Value>, RepositoryError> {
        let starts = self.starts.find(tenant, &[run]).await?;
        let Some((_, said)) = starts.first() else {
            return Ok(None);
        };
        if said.phase != StartPhase::WaitingForRunner {
            return Ok(None);
        }
        let run = ExecutionId(run);
        let record = self.executions.find_by_id_for_tenant(tenant, run);
        let Some(record) = record.await? else {
            return Ok(None);
        };
        let workflow = self
            .workflows
            .find_by_id_visible(tenant, record.workflow_id);
        let Some(workflow) = workflow.await? else {
            return Ok(None);
        };
        let on = named_machine(&record.input).and_then(|named| run_on(&workflow.spec, named));
        let Ok(Some(on)) = on else {
            return Ok(None);
        };
        let sentence = match self.runners.matching(tenant, &workflow, &on).await {
            Ok(found) => self.runners.waits(&on, &found),
            Err(_) => format!("This run waits for {}.", on.said()),
        };
        Ok(Some(serde_json::json!({
            "since": said.since.to_rfc3339(),
            "sentence": sentence,
        })))
    }
}
