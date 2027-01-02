// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Host state (ADR-157 D2, D3): register, read and archive a tenant's
//! `HostState`s, and plan (check mode) or apply one over its edge target
//! through the fleet dispatcher.
//!
//! Every surface reaches host state through this service: REST, the
//! `aegis.host_state.*` tools, and workflows. They all get one validation,
//! one store and one way of running it.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::application::edge::fleet::answered_output::AnsweredOutput;
use crate::application::edge::fleet::dispatcher::FleetInvocation;
use crate::application::edge::fleet::resolver::ResolvedHost;
use crate::application::edge::fleet::{EdgeFleetResolver, FleetDispatcher, FleetEvent};
use crate::application::host_apply_handoff::{
    apply_id, executor_for, HostApply, HostApplyStatus, HostApplyStore, CLAIM_LEASE,
};
use crate::domain::cluster::FleetCommandId;
use crate::domain::edge::{EdgeRouterError, EdgeTarget};
use crate::domain::edge_fleet::{FailurePolicy, FleetDispatchPolicy, FleetMode};
use crate::domain::edge_spoke::{
    DaemonRelease, Spoke, SpokeRepoError, SSH_EDGE_INSTALL, SSH_HOST_APPLY, SSH_HOST_FACTS,
};
use crate::domain::shared_kernel::NodeId;
use std::collections::BTreeMap;

use crate::domain::host_state::{
    redact_secrets, HostState, HostStateManifest, HostStatePin, HostStateRepository, HostStateSpec,
};
use crate::domain::repository::RepositoryError;
use crate::domain::secrets::{AccessContext, SecretPath};
use crate::domain::shared_kernel::TenantId;
use crate::infrastructure::aegis_cluster_proto::SealEnvelope;
use crate::infrastructure::secrets_manager::SecretsManager;

mod apply_card;
pub use apply_card::{ApplyCard, ApprovedHost, ApprovedSpoke};
mod compare;
pub use compare::Comparison;
mod context_check;
mod errors_told;
mod facts_reads;
mod fleet_card;
pub use fleet_card::{fleet_card, reach_on_card, CardRefusal, FleetCard};
mod named_servers;
mod per_host;
mod taken_up;
use taken_up::ApplyAs;
pub use taken_up::TakenUp;

#[derive(Debug, thiserror::Error)]
pub enum HostStateError {
    #[error("the host state is not valid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("no host state named {0}")]
    NotFound(String),
    #[error("its target matches no connected edge: {0}")]
    NoTargets(String),
    #[error("{0}")]
    Repository(#[from] RepositoryError),
    /// A secret the state names could not be read. The sentence names the
    /// secret and its path, never a value.
    #[error("{0}")]
    Unavailable(String),
    /// ADR-157 D6, Placement: the step targets the host of the node that
    /// would run it. The sentence names the host.
    #[error("{0}")]
    OwnHost(String),
    /// A bootstrap of a spoke that already runs an enrolled edge daemon
    /// (ADR-157 Updates, 2026-12-11). The sentence names the daemon and the
    /// tool that replaces it.
    #[error("{0}")]
    Enrolled(String),
    /// Another version of the state became active between a step's
    /// registration and its apply (ADR-157 Update
    /// `host-state-from-the-cut-2026-12-22`, H4). The sentence names both.
    #[error("{0}")]
    Moved(String),
    /// No host of the target was on the card the apply, the fleet call or the
    /// release was approved by. The sentence names each.
    #[error("{0}")]
    NotApproved(String),
}

/// A host whose edge daemon refuses an attested call: a daemon from before
/// the attested hand-off. Every plan and apply is attested, so the plan
/// reports it per host and the apply refuses the host with it.
pub const OLD_DAEMON: &str = "This host's edge daemon is too old to take an attested plan or \
     apply; upgrade the daemon on this host, then run it again.";

/// The daemon's own refusal of an attested call, as a daemon from before
/// the attested hand-off words it.
const OLD_DAEMON_REFUSAL: &str = "inner SealEnvelope missing user_security_token";

/// A host whose edge daemon, or whose hub's, is from before `host.facts`
/// took groups.
pub const OLD_FACTS: &str = "This host's edge daemon, or its hub's, is too old to answer groups \
     of facts; upgrade it, then ask again.";

/// How long one host may take to answer a read of its facts (ADR-175 D8).
const FACTS_DEADLINE: Duration = Duration::from_secs(60);

/// Why a read is refused while another one of the same workspace runs.
const FACTS_READ_RUNNING: &str =
    "a read of this workspace's hosts is still running; ask again when it has answered";

/// How a daemon refuses a tool, and a security context, it does not know.
const UNKNOWN_TOOL_REFUSAL: &str = "is not a recognised local builtin";
const UNKNOWN_CONTEXT_REFUSAL: &str = "not present in merged config";

/// Who a plan or an apply runs for, as the edge reads it (ADR-157 D12).
/// Every caller is attested: a REST action arrives as a sealed call.
#[derive(Debug, Clone)]
pub enum HostStatePrincipal {
    /// A caller attested by the orchestrator: an MCP call (its SEAL
    /// session) or a workflow run (its run's authority). `via` names which,
    /// `reference` the session or run.
    Attested {
        principal: String,
        via: &'static str,
        reference: String,
    },
}

/// The outcome of one fleet run: each edge's result, and the edges the
/// target named that were not reached.
#[derive(Debug, Clone)]
pub struct FleetRun {
    pub fleet_command_id: FleetCommandId,
    pub hosts: Vec<HostRun>,
    pub skipped: Vec<(String, String)>,
}

/// One edge's outcome of a plan or an apply.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HostRun {
    pub node_id: String,
    pub ok: bool,
    /// `host.apply`'s report: `changed`, `failed` and per-resource results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The cluster member that applied this host, in an apply split by
    /// host (ADR-157 D6): never a member on the host itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// The state's version this host now has applied, when it applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_version: Option<i32>,
    /// How this host was reached, when its own edge was away: through which
    /// hub, over SSH.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// What a command wrote to stdout, where it wrote something. Another tool
    /// tells its result in `report`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    /// What a command wrote to stderr, where it wrote something.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
}

/// The outcome of a hub operation over spokes: each host's result, in the
/// order they ran, each naming its executor in `report.ssh_session.hub`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HubRun {
    pub hosts: Vec<HostRun>,
    pub failed_hosts: usize,
    /// Hosts the target named that were not run, each with its reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostStateRun {
    pub name: String,
    pub version: i32,
    pub check: bool,
    pub fleet_command_id: String,
    pub hosts: Vec<HostRun>,
    pub skipped: Vec<(String, String)>,
    /// The run in one sentence, when it did not do every host: each it left
    /// out or failed on, by name ([`HostStateService::told`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Edges that reported a change (or would, in check mode).
    pub changed_hosts: usize,
    pub failed_hosts: usize,
    /// Hosts whose plan left resources out because this version is not
    /// approved for them; each report names them as `not_checked`.
    #[serde(skip_serializing_if = "is_zero")]
    pub not_checked_hosts: usize,
    /// The apply's id, in an apply split by host: a retry under the same
    /// idempotency key is the same apply, and re-runs only the hosts that
    /// did not apply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply_id: Option<String>,
    /// In a plan, how this version differs from the one each host last
    /// applied, from the manifests alone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub compared: Vec<ComparedVersion>,
}

/// A planned version beside the one `hosts` last applied.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ComparedVersion {
    /// The version last applied; none for hosts that never applied the state.
    pub version: Option<i32>,
    pub hosts: Vec<String>,
    /// Each resource that differs, line by line; a secret by its name.
    pub resources: Vec<Value>,
    /// Why the versions could not be compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_compared: Option<String>,
    /// The paths of the files that version had.
    #[serde(skip)]
    paths: Vec<String>,
}

impl HostStateRun {
    /// The run without what only a detailed report tells: what was found equal
    /// and how long each resource took. Hosts are always asked for both, so an
    /// apply's record keeps them.
    pub fn without_detail(mut self) -> Self {
        let reports = self.hosts.iter_mut().filter_map(|h| h.report.as_mut());
        reports.for_each(without_detail);
        self
    }
}

/// Take from `report`, a host's or a provider state's, what only a detailed
/// one tells.
pub fn without_detail(report: &mut Value) {
    let resources = report.get_mut("resources").and_then(Value::as_array_mut);
    let resources = resources.into_iter().flatten();
    for told in resources.filter_map(Value::as_object_mut) {
        told.remove("equal");
        told.remove("took_ms");
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// What a run sends each host. An apply sends the whole state. A plan sends
/// the whole state to the hosts an apply of this version was approved for,
/// and to any other host the state without the programs it names.
struct SentState {
    whole: Value,
    /// The state without its programs, and what the answer says of each;
    /// none when the state names none, or the run is an apply.
    without: Option<(Value, Vec<(usize, Value)>)>,
    approved: Vec<String>,
}

impl SentState {
    /// What `host` is not sent, and what it is sent instead.
    fn held(&self, host: &str) -> Option<&(Value, Vec<(usize, Value)>)> {
        self.without
            .as_ref()
            .filter(|_| !self.approved.iter().any(|h| h == host))
    }

    fn for_host(&self, host: &str) -> &Value {
        self.held(host).map_or(&self.whole, |(state, _)| state)
    }

    /// `run` with each resource its host was not sent in its place in the
    /// state's order.
    fn answered(&self, mut run: HostRun) -> HostRun {
        let Some((_, held)) = self.held(&run.node_id) else {
            return run;
        };
        if let Some(report) = run.report.as_mut().filter(|r| r.is_object()) {
            let mut resources = match report["resources"].take() {
                Value::Array(resources) => resources,
                _ => Vec::new(),
            };
            for (i, resource) in held {
                resources.insert((*i).min(resources.len()), resource.clone());
            }
            report["resources"] = Value::Array(resources);
            report["not_checked"] = held.len().into();
        }
        run
    }
}

/// Where a fleet invoke may run from (ADR-157 D6, Placement: a step that
/// rolls a host is never run from that host).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetPlacement {
    /// From this member: none of its targets is this member's own host.
    Here,
    /// Not from this member, whose own host is a target, and from a member
    /// on another host. The refusal, as this member gives it.
    Elsewhere(String),
    /// From no member: the own host of every live member is a target. The
    /// refusal, with what would run.
    Nowhere(String),
}

/// Why a fleet invoke that names the host of every live member runs nowhere.
const EVERY_MEMBERS_HOST: &str = "the fleet invoke targets the host of every live member of the \
     cluster, and a step that rolls a host is never run from that host, so no member can run it: \
     name the servers one by one, each in a step of its own, and each runs from a member on \
     another server";

/// Why a fleet invoke on the host of the one live member runs nowhere.
const ONLY_MEMBERS_HOST: &str = "the fleet invoke targets the host of the only live member of \
     the cluster, and a step that rolls a host is never run from that host: it can run once a \
     member on another server is live";

/// Where an apply split by host keeps its rows, and which member this is.
struct Handoff {
    store: Arc<dyn HostApplyStore>,
    me: NodeId,
    poll: Duration,
}

pub struct HostStateService {
    repo: Arc<dyn HostStateRepository>,
    resolver: Arc<EdgeFleetResolver>,
    dispatcher: Arc<FleetDispatcher>,
    /// Where a state's `secrets` are read, in the tenant's own store. None
    /// when the daemon runs with no secret store: a state that names a
    /// secret is then refused, never applied with the placeholder.
    secrets: Option<Arc<SecretsManager>>,
    /// The edge daemon on the host this node runs on (ADR-157 D6,
    /// Placement): an apply whose targets include it is refused here, or,
    /// with a hand-off store, applied by a peer.
    own_host: Option<NodeId>,
    handoff: Option<Handoff>,
    /// The platform's public values a state names as `((platform.NAME))`
    /// (AEGIS ADR-171): none without `spec.platform`, and a state that names
    /// one is then refused.
    platform: crate::domain::platform_values::PlatformValues,
    /// Whose hosts are being read now.
    facts_reads: facts_reads::FactsReads,
}

mod left_out;
mod one_apply;
mod through_hub;
pub use through_hub::ThroughHub;

/// The tenant's own store for host state secrets: `host-states/<path>` in
/// the tenant's OpenBao namespace, under `users/<tenant>/` for a person's
/// tenant, whose namespace is shared by its realm (ADR-056).
pub fn host_state_secret_path(tenant: &TenantId, path: &str) -> SecretPath {
    let inner = if tenant.as_str().starts_with("u-") {
        format!("users/{}/host-states/{path}", tenant.as_str())
    } else {
        format!("host-states/{path}")
    };
    SecretPath::for_tenant(tenant.clone(), "kv", inner)
}

/// How long one edge may take to apply a state (packages, image pulls).
const APPLY_DEADLINE: Duration = Duration::from_secs(600);

/// How long a release waits for a hub whose daemon it has just replaced to
/// take commands again. A daemon that starts with no record of the commands
/// it took refuses them for about a minute.
const REPLACED_HUB_LIMIT: Duration = Duration::from_secs(180);
/// How often the hub is asked meanwhile, and how long it may take to answer.
const REPLACED_HUB_POLL: Duration = Duration::from_secs(5);
const REPLACED_HUB_ANSWER: Duration = Duration::from_secs(10);

impl HostStateService {
    pub fn new(
        repo: Arc<dyn HostStateRepository>,
        resolver: Arc<EdgeFleetResolver>,
        dispatcher: Arc<FleetDispatcher>,
        secrets: Option<Arc<SecretsManager>>,
    ) -> Self {
        Self {
            repo,
            resolver,
            dispatcher,
            secrets,
            own_host: None,
            handoff: None,
            platform: Default::default(),
            facts_reads: Default::default(),
        }
    }

    /// The platform's public values, for `((platform.NAME))`.
    pub fn with_platform_values(
        mut self,
        platform: crate::domain::platform_values::PlatformValues,
    ) -> Self {
        self.platform = platform;
        self
    }

    /// The platform values `spec` names, or why this orchestrator cannot
    /// resolve them.
    fn check_platform_values(
        &self,
        spec: &crate::domain::host_state::HostStateSpec,
    ) -> Result<(), HostStateError> {
        match self
            .platform
            .unavailable(&crate::domain::platform_values::used(&spec.resources))
        {
            Some(reason) => Err(HostStateError::Unavailable(reason)),
            None => Ok(()),
        }
    }

    /// Split applies by host (ADR-157 D6, Update of 2026-12-11): this node,
    /// `me`, applies every target host but its own, which the lowest live
    /// member off that host applies through `store`.
    pub fn with_handoff(mut self, store: Arc<dyn HostApplyStore>, me: NodeId) -> Self {
        self.handoff = Some(Handoff {
            store,
            me,
            poll: crate::application::host_apply_handoff::WAIT_POLL,
        });
        self
    }

    /// How often a handed-off host is read while the apply waits for it.
    pub fn with_handoff_poll(mut self, poll: Duration) -> Self {
        if let Some(h) = self.handoff.as_mut() {
            h.poll = poll;
        }
        self
    }

    /// Name the edge daemon on this node's own host (ADR-157 D6, Placement).
    pub fn with_own_host(mut self, edge: NodeId) -> Self {
        self.own_host = Some(edge);
        self
    }

    /// ADR-157 D6, Placement: refuses, with the reason, when applying `name`
    /// would act on this node's own host. Changes nothing. A state that
    /// cannot be read or resolved is not refused here: its run reports that.
    pub async fn check_apply_placement(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<(), HostStateError> {
        // Split by host, an apply never acts on this node's own host: a
        // peer does.
        if self.own_host.is_none() || self.handoff.is_some() {
            return Ok(());
        }
        let Ok(state) = self.get(tenant, name).await else {
            return Ok(());
        };
        let Ok(targets) = self
            .resolver
            .resolve_hosts(tenant, &state.manifest.spec.target)
            .await
        else {
            return Ok(());
        };
        self.refuse_own_host(&format!("host state {name}"), &targets)
    }

    /// ADR-157 D6, Placement: where a fleet invoke over `target` may run
    /// from. Not from this node when it would act on this node's own host:
    /// from a member on another host while one is live whose own host is no
    /// target, and from no member otherwise. The live members are those that
    /// recorded their host, as for an apply split by host; where they cannot
    /// be read, the invoke is left to another member. Changes nothing. A
    /// target that cannot be resolved is not refused here: its run reports
    /// that.
    pub async fn fleet_placement(&self, tenant: &TenantId, target: &EdgeTarget) -> FleetPlacement {
        let Ok(targets) = self.resolver.resolve_hosts(tenant, target).await else {
            return FleetPlacement::Here;
        };
        let Err(refused) = self.refuse_own_host("the fleet invoke", &targets) else {
            return FleetPlacement::Here;
        };
        let elsewhere = FleetPlacement::Elsewhere(refused.to_string());
        let Some(handoff) = &self.handoff else {
            return elsewhere;
        };
        let members = match handoff.store.live_member_hosts().await {
            Ok(members) => members,
            Err(e) => {
                tracing::warn!(error = %e, "The live members' hosts could not be read; a fleet invoke on this node's own host is left to another member");
                return elsewhere;
            }
        };
        let targeted = |host: &NodeId| {
            targets.iter().any(|t| match t {
                ResolvedHost::Daemon(id) => id == host,
                ResolvedHost::Spoke(spoke) => spoke.daemon.as_ref() == Some(host),
            })
        };
        if members.is_empty() || members.iter().any(|m| !targeted(&m.host_edge)) {
            return elsewhere;
        }
        let why = if members.len() > 1 {
            EVERY_MEMBERS_HOST
        } else {
            ONLY_MEMBERS_HOST
        };
        FleetPlacement::Nowhere(why.to_string())
    }

    /// The refusal of a step whose resolved `targets` include this node's
    /// own host: a daemon host, or a spoke whose daemon it is.
    fn refuse_own_host(&self, what: &str, targets: &[ResolvedHost]) -> Result<(), HostStateError> {
        let Some(own) = self.own_host else {
            return Ok(());
        };
        let on_own_host = targets.iter().any(|t| match t {
            ResolvedHost::Daemon(id) => *id == own,
            ResolvedHost::Spoke(spoke) => spoke.daemon == Some(own),
        });
        if on_own_host {
            return Err(HostStateError::OwnHost(format!(
                "{what} targets {own}, the host of the node running this step; a step that rolls \
                 a host is never run from that host: run it from another member"
            )));
        }
        Ok(())
    }

    /// Every problem with a manifest, or none.
    pub fn validate(yaml: &str) -> Vec<String> {
        match HostStateManifest::parse(yaml) {
            Ok(_) => Vec::new(),
            Err(p) => p,
        }
    }

    /// Store a manifest as the next active version of its name.
    pub async fn register(
        &self,
        tenant: &TenantId,
        yaml: &str,
        actor: &str,
    ) -> Result<HostState, HostStateError> {
        let manifest = HostStateManifest::parse(yaml).map_err(HostStateError::Invalid)?;
        Ok(self
            .repo
            .save_version(tenant, yaml, &manifest, actor)
            .await?)
    }

    /// Set `vars` on the active version of `name`, as its next version, by
    /// `actor`; nothing is stored when they are already its values. A deploy
    /// of a new image tag is this, then an apply: the registered state stays
    /// the desired one, and each deploy is a version. Refused, with nothing
    /// stored, when another version than `from` names is active.
    pub async fn set_vars(
        &self,
        tenant: &TenantId,
        name: &str,
        vars: BTreeMap<String, String>,
        from: Option<&HostStatePin>,
        actor: &str,
    ) -> Result<HostState, HostStateError> {
        let current = self.active(tenant, name, from).await?;
        let Some(yaml) = crate::domain::host_state::with_vars(&current.manifest_yaml, &vars)
            .map_err(|e| HostStateError::Invalid(vec![e]))?
        else {
            return Ok(current);
        };
        self.register(tenant, &yaml, actor).await
    }

    /// Register `yaml` as `name`'s next active version unless the active
    /// version is already exactly it (ADR-157 Update
    /// `host-state-from-the-cut-2026-12-22`, H3): by content, so a deploy of
    /// an unchanged file registers nothing. Validated as
    /// `aegis.host_state.update` validates: a valid manifest naming `name`,
    /// whose state is already registered. Answers the version and whether it
    /// was registered now.
    pub async fn register_unless_active(
        &self,
        tenant: &TenantId,
        name: &str,
        yaml: &str,
        actor: &str,
    ) -> Result<(HostState, bool), HostStateError> {
        let manifest = HostStateManifest::parse(yaml).map_err(HostStateError::Invalid)?;
        if manifest.metadata.name != name {
            return Err(HostStateError::Invalid(vec![format!(
                "metadata.name must be {name:?}"
            )]));
        }
        let active = self.get(tenant, name).await?;
        if active.manifest_yaml == yaml {
            return Ok((active, false));
        }
        Ok((self.register(tenant, yaml, actor).await?, true))
    }

    /// The active version of `name`, refused when `pin` names another
    /// (ADR-157 Update `host-state-from-the-cut-2026-12-22`, H4).
    async fn active(
        &self,
        tenant: &TenantId,
        name: &str,
        pin: Option<&HostStatePin>,
    ) -> Result<HostState, HostStateError> {
        let state = self.get(tenant, name).await?;
        if let Some(pin) = pin {
            pin.check(&state).map_err(HostStateError::Moved)?;
        }
        Ok(state)
    }

    pub async fn get(&self, tenant: &TenantId, name: &str) -> Result<HostState, HostStateError> {
        self.repo
            .get_active(tenant, name)
            .await?
            .ok_or_else(|| HostStateError::NotFound(name.to_string()))
    }

    /// Every stored version of `name`, the newest first, an archived state's
    /// too; a name that was never registered is not found.
    pub async fn versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Vec<crate::domain::state_versions::StateVersion>, HostStateError> {
        let versions = self.repo.list_versions(tenant, name).await?;
        if versions.is_empty() {
            return Err(HostStateError::NotFound(name.to_string()));
        }
        Ok(versions)
    }

    /// One stored version of `name`, active or not.
    pub async fn version(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> Result<HostState, HostStateError> {
        self.repo
            .get_version(tenant, name, version)
            .await?
            .ok_or_else(|| HostStateError::NotFound(format!("{name}, version {version}")))
    }

    pub async fn list(&self, tenant: &TenantId) -> Result<Vec<HostState>, HostStateError> {
        Ok(self.repo.list_active(tenant).await?)
    }

    pub async fn archive(&self, tenant: &TenantId, name: &str) -> Result<(), HostStateError> {
        if self.repo.archive(tenant, name).await? {
            Ok(())
        } else {
            Err(HostStateError::NotFound(name.to_string()))
        }
    }

    /// The hosts `target` names, or the refusal with what would help.
    async fn targets_of(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
    ) -> Result<Vec<ResolvedHost>, HostStateError> {
        let refused = match self.resolver.resolve_hosts(tenant, target).await {
            Ok(hosts) => return Ok(hosts),
            Err(e) => e,
        };
        let help = match (target, &refused) {
            (EdgeTarget::Node(id), EdgeRouterError::EdgeUnavailable { .. }) => {
                self.other_way(tenant, id).await
            }
            _ => None,
        };
        Err(HostStateError::NoTargets(match help {
            Some(help) => format!("{refused}; {help}"),
            None => refused.to_string(),
        }))
    }

    /// For a daemon or a spoke that nobody answers for: the spoke of the
    /// same host that would work, or the hubs that are away.
    async fn other_way(&self, tenant: &TenantId, id: &NodeId) -> Option<String> {
        let spokes = self.resolver.spokes();
        let named = spokes.get(tenant, id).await.ok()?;
        let daemon = match &named {
            Some(spoke) => match spoke.daemon {
                Some(daemon) => daemon,
                None => return Some(format!("its hub {} is away", spoke.hub)),
            },
            None => *id,
        };
        if self.resolver.registry().is_connected(&daemon) {
            return Some(format!(
                "the host's own edge {daemon} answers: name that as the target"
            ));
        }
        let entries: Vec<Spoke> = spokes
            .list_by_daemon(tenant, &daemon)
            .await
            .ok()?
            .into_iter()
            .filter(|s| s.hub != daemon)
            .collect();
        if entries.is_empty() {
            return Some(
                "this host has no spoke entry on another hub, so only its own edge reaches it"
                    .into(),
            );
        }
        if let Ok(Some(route)) = self.resolver.route_for_daemon(tenant, &daemon).await {
            let answers = self
                .resolver
                .resolve_hosts(tenant, &EdgeTarget::Node(route.id))
                .await
                .is_ok();
            if answers {
                return Some(format!(
                    "its spoke {} ({}) through hub {} would work: name {daemon}, and it is chosen \
                     by itself",
                    route.name, route.id, route.hub
                ));
            }
        }
        let tried: Vec<String> = entries
            .iter()
            .map(|s| format!("{} through hub {}", s.name, s.hub))
            .collect();
        Some(format!("no hub reaches it either: {}", tried.join(", ")))
    }

    /// The hosts `target` names that nothing reaches, each with the words
    /// for the run's record.
    async fn unreached(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        hosts: &[ResolvedHost],
    ) -> Result<Vec<(String, String)>, HostStateError> {
        Ok(self
            .resolver
            .unreached(tenant, target, hosts)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?
            .into_iter()
            .map(|id| {
                (
                    id.to_string(),
                    "not reached: the host's own edge is away, and no live hub holds a spoke for it"
                        .to_string(),
                )
            })
            .collect())
    }

    /// For each of `targets` reached through a hub because its own edge is
    /// away: the sentence that says so, by the host's id in the run.
    fn routes_of(&self, targets: &[ResolvedHost]) -> BTreeMap<String, String> {
        targets
            .iter()
            .filter_map(|t| match t {
                ResolvedHost::Spoke(spoke) => Some(spoke),
                ResolvedHost::Daemon(_) => None,
            })
            .filter_map(|spoke| {
                let daemon = spoke.daemon?;
                (!self.resolver.registry().is_connected(&daemon)).then(|| {
                    (
                        spoke.id.to_string(),
                        format!(
                            "reached over SSH through hub {}, because the host's own edge \
                             {daemon} is away",
                            spoke.hub
                        ),
                    )
                })
            })
            .collect()
    }

    /// Plan (`check`) or apply the active version of `name` over its target,
    /// one host at a time, stopping at the first host that fails. The
    /// target's daemons run `host.apply` themselves; each of its spokes is
    /// reached through its hub, which runs `ssh.host.apply` with the spoke's
    /// SSH private key, read from the tenant's store for this run alone
    /// (ADR-157 D10). `principal` is who the run is for, carried in the
    /// inner SEAL envelope the edge checks (D12).
    pub async fn run(
        &self,
        tenant: &TenantId,
        name: &str,
        check: bool,
        principal: &HostStatePrincipal,
    ) -> Result<HostStateRun, HostStateError> {
        self.run_pinned(tenant, name, check, principal, None).await
    }

    /// [`HostStateService::run`], of exactly the version `pin` names when it
    /// names one (ADR-157 Update `host-state-from-the-cut-2026-12-22`, H4):
    /// refused, with nothing sent to a host, when another version of `name`
    /// is active.
    pub async fn run_pinned(
        &self,
        tenant: &TenantId,
        name: &str,
        check: bool,
        principal: &HostStatePrincipal,
        pin: Option<&HostStatePin>,
    ) -> Result<HostStateRun, HostStateError> {
        self.run_on(tenant, name, check, principal, pin, None).await
    }

    /// [`HostStateService::run_pinned`] over only the hosts `card` names, for
    /// an apply its person approved by that card. A host of the target that
    /// is not on it is sent nothing and is named in `skipped`.
    pub async fn run_on(
        &self,
        tenant: &TenantId,
        name: &str,
        check: bool,
        principal: &HostStatePrincipal,
        pin: Option<&HostStatePin>,
        card: Option<&[ApprovedHost]>,
    ) -> Result<HostStateRun, HostStateError> {
        if !check && self.handoff.is_some() {
            return self
                .apply_split_pinned(tenant, name, principal, ApplyAs::Call(None), pin, card)
                .await;
        }
        let state = self.active(tenant, name, pin).await?;
        self.run_state(tenant, state, check, principal, card, None)
            .await
    }

    /// Plan or apply `state` over its target. `proposed` is given for the plan
    /// of a text nobody approved: no host is sent a secret or a command of it,
    /// and `proposed` holds the values to scrub from their reports.
    async fn run_state(
        &self,
        tenant: &TenantId,
        state: HostState,
        check: bool,
        principal: &HostStatePrincipal,
        card: Option<&[ApprovedHost]>,
        proposed: Option<BTreeMap<String, String>>,
    ) -> Result<HostStateRun, HostStateError> {
        let target = &state.manifest.spec.target;
        let targets = if check {
            self.targets_of(tenant, target).await?
        } else {
            self.targets_of_apply(tenant, &state).await?
        };
        let mut skipped = self.unreached(tenant, target, &targets).await?;
        let (targets, not_approved) = self.only_approved(tenant, targets, card).await?;
        skipped.extend(not_approved);
        let reached = (targets, skipped);
        if state.manifest.spec.host_vars.is_empty() {
            self.run_over(tenant, state, reached, check, principal, proposed)
                .await
        } else {
            self.run_each(tenant, &state, reached, check, principal, proposed)
                .await
        }
    }

    /// [`Self::run_state`] over the hosts it found. Each is sent the same.
    async fn run_over(
        &self,
        tenant: &TenantId,
        mut state: HostState,
        (targets, mut skipped): per_host::Reached,
        check: bool,
        principal: &HostStatePrincipal,
        proposed: Option<BTreeMap<String, String>>,
    ) -> Result<HostStateRun, HostStateError> {
        // As it is written, before a plan leaves out what it does not send.
        let written = check.then(|| state.manifest.spec.clone());
        let secret_checks = if check {
            state.manifest.spec.take_secret_checks()
        } else {
            Vec::new()
        };
        let name = &state.name;
        // A plan on a node that splits its applies reaches each host as an
        // apply may: attested, as a member the host is handed to reaches it.
        // A daemon that cannot take that is reported, and every host is
        // asked, so the plan passes only when its apply can.
        let planned;
        let (principal, failure) = if check && self.handoff.is_some() {
            planned = HostStatePrincipal::Attested {
                principal: principal_name(principal),
                via: "host_state_plan",
                reference: format!("{name}@{}", state.version),
            };
            (&planned, FailurePolicy::ContinueOnError)
        } else if check {
            (principal, FailurePolicy::ContinueOnError)
        } else {
            (principal, FailurePolicy::FailFast)
        };
        let spec = &state.manifest.spec;
        let unapproved = proposed.is_some();
        let mut secrets = match proposed {
            Some(known) => known,
            None => self.read_secrets(tenant, spec).await?,
        };
        let routes = self.routes_of(&targets);
        if !check {
            self.refuse_own_host(&format!("host state {name}"), &targets)?;
        }
        self.check_platform_values(spec)?;
        let approved =
            !check || (!unapproved && self.approved_on_each(tenant, &state, &targets).await?);
        let (state_arg, left_out) = if check || unapproved {
            let (mut planned, left_out) = if unapproved {
                spec.plan_state(&BTreeMap::new(), &self.platform, false)
            } else {
                let secrets_approved = spec.secrets.is_empty() || approved;
                spec.plan_state(&secrets, &self.platform, secrets_approved)
            };
            spec.mark_for_report(&mut planned, &secrets, approved);
            (planned, left_out)
        } else {
            (self.sent_by_an_apply(spec, &secrets), Vec::new())
        };
        let compared = match &written {
            Some(now) => {
                self.compared_with_applied(tenant, name, now, &targets)
                    .await?
            }
            None => Vec::new(),
        };
        // A text nobody approved is approved for no host.
        let approvable: &[ResolvedHost] = if unapproved { &[] } else { &targets };
        let sent = self
            .sent_state(tenant, &state, state_arg, check, approvable)
            .await?;
        let daemons: Vec<NodeId> = targets
            .iter()
            .filter_map(|t| match t {
                ResolvedHost::Daemon(id) => Some(*id),
                ResolvedHost::Spoke(_) => None,
            })
            .collect();
        let spokes: Vec<Spoke> = targets
            .into_iter()
            .filter_map(|t| match t {
                ResolvedHost::Spoke(s) => Some(*s),
                ResolvedHost::Daemon(_) => None,
            })
            .collect();

        let mut fleet_command_id = None;
        let mut hosts = Vec::new();
        if !daemons.is_empty() {
            let (whole, without): (Vec<NodeId>, Vec<NodeId>) = daemons
                .into_iter()
                .partition(|id| sent.held(&id.to_string()).is_none());
            for nodes in [whole, without] {
                let Some(first) = nodes.first() else {
                    continue;
                };
                let state_arg = sent.for_host(&first.to_string());
                let args = serde_json::json!({ "state": state_arg, "check": check });
                let asked: Vec<String> = nodes.iter().map(ToString::to_string).collect();
                let fleet = self
                    .dispatch_fleet_with(
                        tenant,
                        nodes,
                        "host.apply",
                        args,
                        spec.security_context(),
                        FleetMode::Sequential,
                        failure.clone(),
                        principal,
                    )
                    .await?;
                fleet_command_id.get_or_insert(fleet.fleet_command_id);
                hosts.extend(fleet.hosts.into_iter().map(|h| sent.answered(h)));
                skipped.extend(fleet.skipped);
                // An apply stops at the first host that fails, and the fleet
                // says nothing of the hosts after it (AEGIS ADR-157 D6).
                for host in asked {
                    let told = hosts.iter().any(|h: &HostRun| h.node_id == host)
                        || skipped.iter().any(|(id, _)| *id == host);
                    if !told {
                        skipped.push((host, "not applied: an earlier host did not apply".into()));
                    }
                }
            }
        }
        for spoke in spokes {
            if !check && hosts.iter().any(|h: &HostRun| !h.ok) {
                skipped.push((
                    spoke.id.to_string(),
                    "not reached: an earlier host failed".into(),
                ));
                continue;
            }
            let key_name = format!("ssh_key:{}", spoke.name);
            let key = match self.key_for_hub(tenant, &key_name, &spoke).await {
                Ok(k) => k,
                Err(e) => {
                    hosts.push(HostRun {
                        node_id: spoke.id.to_string(),
                        ok: false,
                        report: None,
                        error: Some(e.to_string()),
                        ..HostRun::default()
                    });
                    continue;
                }
            };
            let args = serde_json::json!({
                "state": sent.for_host(&spoke.id.to_string()),
                "check": check,
                "spoke": spoke_access(&spoke, &key),
            });
            secrets.insert(key_name, key);
            let fleet = self
                .dispatch_fleet(
                    tenant,
                    vec![spoke.hub],
                    SSH_HOST_APPLY,
                    args,
                    spec.security_context(),
                    FleetMode::Sequential,
                    principal,
                )
                .await?;
            fleet_command_id.get_or_insert(fleet.fleet_command_id);
            // The host is the spoke; its hub is named in the report's
            // `ssh_session`.
            hosts.extend(fleet.hosts.into_iter().map(|h| {
                sent.answered(HostRun {
                    node_id: spoke.id.to_string(),
                    ..h
                })
            }));
            skipped.extend(
                fleet
                    .skipped
                    .into_iter()
                    .map(|(_, why)| (spoke.id.to_string(), why)),
            );
        }
        let hosts = hosts
            .into_iter()
            .map(|h| HostRun {
                route: routes.get(&h.node_id).cloned(),
                report: h.report.map(|mut r| {
                    spec.keep_back(&mut r);
                    if !approved {
                        spec.without_what_a_host_holds(&mut r);
                    }
                    if !check {
                        without_file_words(&mut r);
                    }
                    redact_secrets(&with_unsent(r, &left_out), &secrets)
                }),
                error: h.error.map(|e| errors_told::without(e, &secrets)),
                ..h
            })
            .collect();
        let mut hosts = with_left_out(hosts, &secret_checks);
        if check {
            let resources = spec.told_resources();
            for host in &mut hosts {
                name_files(host, &resources, &compared);
            }
        }
        let mut run = summarise(
            &state,
            check,
            fleet_command_id.unwrap_or_default(),
            hosts,
            skipped,
        );
        run.compared = compared;
        Ok(run)
    }

    /// The state `name` as `now` writes it for `targets`, beside the version
    /// each of them last applied, as that one was written for it. A node that
    /// keeps no applies knows of none and says nothing.
    async fn compared_with_applied(
        &self,
        tenant: &TenantId,
        name: &str,
        now: &HostStateSpec,
        targets: &[ResolvedHost],
    ) -> Result<Vec<ComparedVersion>, HostStateError> {
        /// A version, what it gave some hosts or why that is not known, and
        /// those hosts.
        type Given = (
            Option<i32>,
            Result<Option<HostStateSpec>, String>,
            Vec<String>,
        );
        let Some(h) = &self.handoff else {
            return Ok(Vec::new());
        };
        let applied = h
            .store
            .applied_versions(tenant, name)
            .await
            .map_err(|e| HostStateError::Unavailable(e.to_string()))?;
        let version_of = |host: &str| {
            let last = applied.iter().find(|(id, _)| id.as_str() == host);
            last.map(|(_, version)| *version)
        };
        let versions: std::collections::BTreeSet<i32> = targets
            .iter()
            .filter_map(|target| version_of(&target.id().to_string()))
            .collect();
        let mut specs: BTreeMap<i32, HostStateSpec> = BTreeMap::new();
        for version in versions {
            if let Ok(Some(found)) = self.repo.get_version(tenant, name, version).await {
                specs.insert(version, found.manifest.spec);
            }
        }
        // The hosts that were given the same are compared once.
        let mut given: Vec<Given> = Vec::new();
        for target in targets {
            let host = target.id().to_string();
            let version = version_of(&host);
            let earlier = match version.map(|v| (v, specs.get(&v))) {
                None => Ok(None),
                Some((v, None)) => Err(format!("version {v} could not be read")),
                Some((v, Some(spec))) => spec
                    .for_host(&per_host::vars_key(target))
                    .map(Some)
                    .ok_or_else(|| format!("version {v} has no values for this host")),
            };
            let same = given
                .iter_mut()
                .find(|(v, spec, _)| *v == version && *spec == earlier);
            match same {
                Some((_, _, hosts)) => hosts.push(host),
                None => given.push((version, earlier, vec![host])),
            }
        }
        let mut told = Vec::new();
        for (version, earlier, hosts) in given {
            let earlier = match earlier {
                Ok(earlier) => earlier,
                Err(why) => {
                    told.push(ComparedVersion {
                        version,
                        hosts,
                        not_compared: Some(why),
                        ..ComparedVersion::default()
                    });
                    continue;
                }
            };
            let resources = crate::domain::host_state_compared::compared(earlier.as_ref(), now);
            let files = earlier.iter().flat_map(|spec| spec.told_resources());
            let paths = files.filter_map(|r| r.get("path")?.as_str().map(str::to_string));
            told.push(ComparedVersion {
                version,
                hosts,
                resources,
                not_compared: None,
                paths: paths.collect(),
            });
        }
        Ok(told)
    }

    /// What a plan (`check`) or an apply of `state`, rendered as `whole`,
    /// sends each host. A node that keeps no applies knows of no approval.
    async fn sent_state(
        &self,
        tenant: &TenantId,
        state: &HostState,
        whole: Value,
        check: bool,
        targets: &[ResolvedHost],
    ) -> Result<SentState, HostStateError> {
        let without = check
            .then(|| crate::domain::host_state::without_programs(&whole))
            .filter(|(_, held)| !held.is_empty());
        let approved = match (&self.handoff, &without) {
            (Some(h), Some(_)) => {
                self.approved_as_enrolled(h, tenant, (&state.name, state.version), targets)
                    .await?
            }
            _ => Vec::new(),
        };
        Ok(SentState {
            whole,
            without,
            approved,
        })
    }

    /// Apply the active version of `name`, split by host (ADR-157 D6,
    /// Update of 2026-12-11), one host at a time in target order, stopping
    /// at the first host that does not apply; the hosts after it are
    /// reported as not applied. This node applies every host but its own;
    /// its own host is applied by the lowest live member off it, or reported
    /// as not applied when there is none. `key`, the caller's idempotency
    /// key, makes a retry the same apply: hosts that applied are not run
    /// again, and hosts that did not are.
    pub async fn apply_split(
        &self,
        tenant: &TenantId,
        name: &str,
        principal: &HostStatePrincipal,
        key: Option<&str>,
    ) -> Result<HostStateRun, HostStateError> {
        self.apply_split_pinned(tenant, name, principal, ApplyAs::Call(key), None, None)
            .await
    }

    /// [`HostStateService::apply_split`] of exactly the version `pin` names
    /// when it names one (ADR-157 Update `host-state-from-the-cut-2026-12-22`,
    /// H4), over only the hosts `card` names when the apply had one. `this`
    /// says which apply it is.
    async fn apply_split_pinned(
        &self,
        tenant: &TenantId,
        name: &str,
        principal: &HostStatePrincipal,
        this: ApplyAs<'_>,
        pin: Option<&HostStatePin>,
        card: Option<&[ApprovedHost]>,
    ) -> Result<HostStateRun, HostStateError> {
        let Some(h) = self.handoff.as_ref() else {
            return Box::pin(self.run_on(tenant, name, false, principal, pin, card)).await;
        };
        let unavailable = |e: anyhow::Error| HostStateError::Unavailable(e.to_string());
        let state = self.active(tenant, name, pin).await?;
        let spec = &state.manifest.spec;
        // An apply taken up has changed servers already, and has waited.
        let taken_up = matches!(&this, ApplyAs::Approved(approved) if approved.rest.is_some());
        let targets = if taken_up {
            self.targets_of(tenant, &spec.target).await?
        } else {
            self.targets_of_apply(tenant, &state).await?
        };
        let mut skipped = self.unreached(tenant, &spec.target, &targets).await?;
        let (targets, not_approved) = self.only_approved(tenant, targets, card).await?;
        skipped.extend(not_approved);
        let routes = self.routes_of(&targets);
        let prepared = self.prepare(tenant, spec, &targets).await?;
        let members = h.store.live_member_hosts().await.map_err(unavailable)?;
        // Of an approved apply: every host it is for, kept on each row, and,
        // when it is taken up, those it still has to come to.
        let (apply, planned, left) = match this {
            ApplyAs::Call(key) => (apply_id(tenant, name, state.version, key), None, None),
            ApplyAs::Approved(approved) => match approved.rest {
                Some(rest) => (approved.id, Some(rest.planned), Some(rest.left)),
                None => {
                    let all = targets.iter().map(|t| t.id().to_string()).collect();
                    (approved.id, Some(all), None)
                }
            },
        };
        let who = principal_name(principal);
        self.check_platform_values(spec)?;
        let enrolled = self
            .resolver
            .enrolments(tenant)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?;

        let mut fleet_command_id = None;
        let mut hosts: Vec<HostRun> = Vec::new();
        for target in targets {
            let (host, on) = match &target {
                ResolvedHost::Daemon(id) => (id.to_string(), Some(*id)),
                ResolvedHost::Spoke(s) => (s.id.to_string(), s.daemon),
            };
            if left.as_ref().is_some_and(|left| !left.contains(&host)) {
                continue;
            }
            if hosts.iter().any(|r| !r.ok) {
                skipped.push((host, "not applied: an earlier host did not apply".into()));
                continue;
            }
            let executor = match on {
                Some(daemon) => executor_for(daemon, h.me, self.own_host, &members),
                None => Some(h.me),
            };
            let Some(executor) = executor else {
                hosts.push(HostRun {
                    node_id: host,
                    ok: false,
                    error: Some(
                        "not applied: this is the serving node's own host, and no live member \
                         off it could apply it"
                            .into(),
                    ),
                    ..HostRun::default()
                });
                continue;
            };
            let mut new = HostApply::new(
                apply,
                host.clone(),
                tenant.clone(),
                state.name.clone(),
                state.version,
                executor,
                who.clone(),
            );
            let opened = match &planned {
                Some(planned) => {
                    new.planned = planned.clone();
                    h.store.open_once(&new).await
                }
                None => {
                    let since = enrolled.get(&target.edge()).copied();
                    h.store.open(&new, since).await
                }
            };
            let row = opened.map_err(unavailable)?;
            if row.status.finished() {
                hosts.push(host_run_of(&row));
                continue;
            }
            let mine = row.executor == h.me
                && row.status == HostApplyStatus::Pending
                && h.store
                    .claim(apply, &host, h.me, chrono::Utc::now() + lease())
                    .await
                    .map_err(unavailable)?;
            if mine {
                let key = per_host::vars_key(&target);
                let (state_arg, mut secrets) = prepared.get(&key).cloned().ok_or_else(|| {
                    HostStateError::Unavailable(format!("what {key} is sent was not prepared"))
                })?;
                let (id, run) = self
                    .run_host(
                        tenant,
                        spec,
                        &one_apply::named(&state_arg, apply, &state),
                        &mut secrets,
                        &target,
                        principal,
                    )
                    .await?;
                let run = one_apply::told(run);
                if let Some(id) = id {
                    fleet_command_id.get_or_insert(id);
                }
                h.store
                    .finish(apply, &host, run.ok, run.report.clone(), run.error.clone())
                    .await
                    .map_err(unavailable)?;
                hosts.push(HostRun {
                    executor: Some(h.me.to_string()),
                    applied_version: run.ok.then_some(state.version),
                    ..run
                });
            } else {
                hosts.push(self.wait_for(h, apply, &host).await.map_err(unavailable)?);
            }
        }
        for host in &mut hosts {
            host.route = routes.get(&host.node_id).cloned();
        }
        let mut run = summarise(
            &state,
            false,
            fleet_command_id.unwrap_or_default(),
            hosts,
            skipped,
        );
        run.apply_id = Some(apply.to_string());
        Ok(run)
    }

    /// The hosts of `targets` an apply of this name and version was approved
    /// for since the edge that reaches each was enrolled. An edge enrolled
    /// again may be another machine, and what was approved before is not
    /// approved for it. An approved apply was approved for every host it
    /// began with, also for those it never came to. A target counts by its
    /// own id in a run, exactly: a spoke names its daemon itself, so one
    /// registered since is not the host that was approved under that
    /// daemon's id.
    async fn approved_as_enrolled(
        &self,
        h: &Handoff,
        tenant: &TenantId,
        (name, version): (&str, i32),
        targets: &[ResolvedHost],
    ) -> Result<Vec<String>, HostStateError> {
        let approvals = h
            .store
            .approvals(tenant, name, version)
            .await
            .map_err(|e| HostStateError::Unavailable(e.to_string()))?;
        let enrolled = self
            .resolver
            .enrolments(tenant)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?;
        Ok(targets
            .iter()
            .filter_map(|t| {
                let (host, since) = (t.id().to_string(), enrolled.get(&t.edge())?);
                approvals
                    .iter()
                    .any(|(id, at)| *id == host && at >= since)
                    .then_some(host)
            })
            .collect())
    }

    /// Whether an apply of exactly this version was approved for each of
    /// `targets`, as each is enrolled now. A node that keeps no applies knows
    /// of no approval.
    async fn approved_on_each(
        &self,
        tenant: &TenantId,
        state: &HostState,
        targets: &[ResolvedHost],
    ) -> Result<bool, HostStateError> {
        let Some(h) = &self.handoff else {
            return Ok(false);
        };
        let version = (state.name.as_str(), state.version);
        let approved = self
            .approved_as_enrolled(h, tenant, version, targets)
            .await?;
        Ok(targets
            .iter()
            .all(|t| approved.contains(&t.id().to_string())))
    }

    /// Wait for a host another member applies, until it finishes or the
    /// longest apply has passed.
    async fn wait_for(
        &self,
        h: &Handoff,
        apply: uuid::Uuid,
        host: &str,
    ) -> anyhow::Result<HostRun> {
        let deadline = tokio::time::Instant::now() + lease();
        loop {
            match h.store.get(apply, host).await? {
                Some(row) if row.status.finished() => return Ok(host_run_of(&row)),
                Some(row) if tokio::time::Instant::now() >= deadline => {
                    return Ok(HostRun {
                        node_id: host.to_string(),
                        ok: false,
                        error: Some(format!(
                            "not confirmed: member {} has not finished this host; its outcome \
                             is recorded when it does",
                            row.executor
                        )),
                        executor: Some(row.executor.to_string()),
                        ..HostRun::default()
                    })
                }
                Some(_) => tokio::time::sleep(h.poll).await,
                None => anyhow::bail!("apply {apply} has no row for host {host}"),
            }
        }
    }

    /// Apply the hosts other members handed to this one: each once, as the
    /// apply's person attested by this orchestrator (D12). A host whose
    /// executor stopped mid-apply is failed first, never run again. The
    /// number of hosts this node ran.
    pub async fn drain_handoffs(&self) -> anyhow::Result<usize> {
        let Some(h) = self.handoff.as_ref() else {
            return Ok(0);
        };
        h.store.fail_lapsed(chrono::Utc::now()).await?;
        let mut ran = 0;
        for row in h.store.pending_for(h.me).await? {
            if !h
                .store
                .claim(row.apply_id, &row.host, h.me, chrono::Utc::now() + lease())
                .await?
            {
                continue;
            }
            ran += 1;
            let run = match self.run_handed(&row).await {
                Ok(run) => run,
                Err(e) => HostRun {
                    node_id: row.host.clone(),
                    ok: false,
                    error: Some(e.to_string()),
                    ..HostRun::default()
                },
            };
            h.store
                .finish(row.apply_id, &row.host, run.ok, run.report, run.error)
                .await?;
        }
        Ok(ran)
    }

    async fn run_handed(&self, row: &HostApply) -> Result<HostRun, HostStateError> {
        let state = self.get(&row.tenant_id, &row.state_name).await?;
        if state.version != row.version {
            return Err(HostStateError::Unavailable(format!(
                "not applied: {} moved from version {} to {} before this host was applied",
                row.state_name, row.version, state.version
            )));
        }
        let spec = &state.manifest.spec;
        let target = self
            .resolver
            .resolve_hosts(&row.tenant_id, &spec.target)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?
            .into_iter()
            .find(|t| match t {
                ResolvedHost::Daemon(id) => id.to_string() == row.host,
                ResolvedHost::Spoke(s) => s.id.to_string() == row.host,
            })
            .ok_or_else(|| {
                HostStateError::NoTargets(format!(
                    "not applied: {} is no longer a connected target of {}",
                    row.host, row.state_name
                ))
            })?;
        self.refuse_enrolled_again(row, &target).await?;
        // D6 kept exactly: whatever was decided elsewhere, this node never
        // applies its own host.
        self.refuse_own_host(
            &format!("host state {}", row.state_name),
            std::slice::from_ref(&target),
        )?;
        let principal = HostStatePrincipal::Attested {
            principal: row.principal.clone(),
            via: "host_state_handoff",
            reference: row.apply_id.to_string(),
        };
        self.check_platform_values(spec)?;
        let spec = &Self::spec_for(spec, &target)?;
        let mut secrets = self.read_secrets(&row.tenant_id, spec).await?;
        let state_arg = self.sent_by_an_apply(spec, &secrets);
        let (_, run) = self
            .run_host(
                &row.tenant_id,
                spec,
                &one_apply::named(&state_arg, row.apply_id, &state),
                &mut secrets,
                &target,
                &principal,
            )
            .await?;
        Ok(one_apply::told(run))
    }

    /// Refuse a handed host when its edge, or the hub it is reached through,
    /// was enrolled again after the apply opened its row: that may be another
    /// machine than the one approved.
    async fn refuse_enrolled_again(
        &self,
        row: &HostApply,
        target: &ResolvedHost,
    ) -> Result<(), HostStateError> {
        let Some(h) = self.handoff.as_ref() else {
            return Ok(());
        };
        let version = (row.state_name.as_str(), row.version);
        let target = std::slice::from_ref(target);
        let approved = self
            .approved_as_enrolled(h, &row.tenant_id, version, target)
            .await?;
        if approved.contains(&row.host) {
            return Ok(());
        }
        Err(HostStateError::NotApproved(format!(
            "not applied: {}, or the hub it is reached through, was enrolled again after this \
             apply was approved",
            row.host
        )))
    }

    /// Apply one host: a daemon runs `host.apply` itself, a spoke is
    /// reached through its hub with its key read for this run. The report
    /// and error come back with the state's secrets redacted.
    async fn run_host(
        &self,
        tenant: &TenantId,
        spec: &crate::domain::host_state::HostStateSpec,
        state_arg: &Value,
        secrets: &mut BTreeMap<String, String>,
        target: &ResolvedHost,
        principal: &HostStatePrincipal,
    ) -> Result<(Option<FleetCommandId>, HostRun), HostStateError> {
        let (host, nodes, tool, args) = match target {
            ResolvedHost::Daemon(id) => (
                id.to_string(),
                vec![*id],
                "host.apply",
                serde_json::json!({ "state": state_arg, "check": false }),
            ),
            ResolvedHost::Spoke(spoke) => {
                let key_name = format!("ssh_key:{}", spoke.name);
                let key = match self.key_for_hub(tenant, &key_name, spoke).await {
                    Ok(k) => k,
                    Err(e) => {
                        return Ok((
                            None,
                            HostRun {
                                node_id: spoke.id.to_string(),
                                ok: false,
                                error: Some(e.to_string()),
                                ..HostRun::default()
                            },
                        ))
                    }
                };
                let args = serde_json::json!({
                    "state": state_arg,
                    "check": false,
                    "spoke": spoke_access(spoke, &key),
                });
                secrets.insert(key_name, key);
                (spoke.id.to_string(), vec![spoke.hub], SSH_HOST_APPLY, args)
            }
        };
        let fleet = self
            .dispatch_fleet(
                tenant,
                nodes,
                tool,
                args,
                spec.security_context(),
                FleetMode::Sequential,
                principal,
            )
            .await?;
        let run = match fleet.hosts.into_iter().next() {
            Some(r) => HostRun { node_id: host, ..r },
            None => HostRun {
                node_id: host,
                ok: false,
                error: Some(
                    fleet
                        .skipped
                        .into_iter()
                        .next()
                        .map(|(_, why)| format!("not reached: {why}"))
                        .unwrap_or_else(|| "not reached".into()),
                ),
                ..HostRun::default()
            },
        };
        Ok((
            Some(fleet.fleet_command_id),
            HostRun {
                report: run.report.map(|mut r| {
                    spec.keep_back(&mut r);
                    without_file_words(&mut r);
                    redact_secrets(&r, secrets)
                }),
                error: run.error.map(|e| errors_told::without(e, secrets)),
                ..run
            },
        ))
    }

    /// Install `release` as the edge daemon of every host `target` names,
    /// one at a time, stopping at the first failure (ADR-157 D10). Each host
    /// is reached as a spoke of a hub that is not itself: a daemon host
    /// through the spoke entry of the hub that reaches it now (for a hub
    /// ring member, the ring's effective hub, Update R3), and a daemon is
    /// never the executor of its own replacement. A hub whose daemon this
    /// release has replaced is used once it takes commands again. Over a
    /// target, only live daemons are replaced; a named host is released even
    /// while down. The
    /// run record names each host's executor in its `ssh_session`.
    pub async fn release_daemons(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        release: &DaemonRelease,
        principal: &HostStatePrincipal,
    ) -> Result<HubRun, HostStateError> {
        self.release_daemons_on(tenant, target, release, principal, None)
            .await
    }

    /// [`Self::release_daemons`], on the hosts `card` named and no other when
    /// a person approved it. Every other host is named with the reason it got
    /// nothing; refused when no host of the card is left.
    pub async fn release_daemons_on(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        release: &DaemonRelease,
        principal: &HostStatePrincipal,
        card: Option<&[ApprovedHost]>,
    ) -> Result<HubRun, HostStateError> {
        let problems = release.problems();
        if !problems.is_empty() {
            return Err(HostStateError::Invalid(problems));
        }
        let spokes = self.resolver.spokes();
        let unavailable = |e: SpokeRepoError| HostStateError::Unavailable(e.to_string());
        let no_entry = |id: &NodeId| {
            format!(
                "{id} has no spoke entry: a daemon is replaced only by a different edge over \
                 SSH, so register its host as a spoke of another hub"
            )
        };
        // Each host by its own id, with the spoke it is released through.
        let mut hosts: Vec<(NodeId, Result<Spoke, String>)> = Vec::new();
        let mut skipped: Vec<(NodeId, String)> = Vec::new();
        match target {
            // A named host is released even while its daemon is down: that
            // is when a release is most needed.
            EdgeTarget::Node(id) => {
                let named = match spokes.get(tenant, id).await.map_err(unavailable)? {
                    Some(s) => match s.daemon {
                        Some(d) => self.route(tenant, &d).await?.or(Some(s)),
                        None => Some(s),
                    },
                    None => self.route(tenant, id).await?,
                };
                let host = named.as_ref().map_or(*id, |s| s.daemon.unwrap_or(s.id));
                hosts.push((host, named.ok_or_else(|| no_entry(id))));
            }
            _ => {
                let resolved = match self.resolver.resolve_hosts(tenant, target).await {
                    // The hosts of the card are named one by one below.
                    Err(EdgeRouterError::NoMatchingEdges) if card.is_some() => Vec::new(),
                    resolved => resolved.map_err(|e| HostStateError::NoTargets(e.to_string()))?,
                };
                for host in resolved {
                    match host {
                        // A release over a target replaces live daemons: a
                        // host whose daemon is down is released by naming
                        // it alone.
                        ResolvedHost::Spoke(s)
                            if s.daemon
                                .is_some_and(|d| !self.resolver.registry().is_connected(&d)) =>
                        {
                            let d = s.daemon.unwrap_or(s.id);
                            skipped.push((
                                d,
                                format!(
                                    "daemon {d} is not connected: a release over a target replaces \
                                     live daemons; name it alone to release it while it is down"
                                ),
                            ));
                        }
                        ResolvedHost::Spoke(s) => {
                            hosts.push((s.daemon.unwrap_or(s.id), Ok(*s)));
                        }
                        ResolvedHost::Daemon(id) => {
                            let route = self.route(tenant, &id).await?;
                            hosts.push((id, route.ok_or_else(|| no_entry(&id))));
                        }
                    }
                }
            }
        }
        if let Some(card) = card {
            self.keep_to_card(tenant, target, card, &mut hosts, &mut skipped)
                .await?;
        }
        let skipped = skipped.into_iter().map(|(id, why)| (id.to_string(), why));
        let mut run = HubRun {
            skipped: skipped.collect(),
            ..HubRun::default()
        };
        let mut seen = std::collections::HashSet::new();
        let mut released = std::collections::HashSet::new();
        for (_, host) in hosts {
            if run.hosts.iter().any(|h| !h.ok) {
                break;
            }
            let spoke = match host {
                Ok(s) => s,
                Err(e) => {
                    run.hosts.push(HostRun {
                        node_id: String::new(),
                        ok: false,
                        report: None,
                        error: Some(e),
                        ..HostRun::default()
                    });
                    continue;
                }
            };
            let through_replaced = released.contains(&spoke.hub);
            if !seen.insert(spoke.id) || spoke.daemon.is_some_and(|d| !released.insert(d)) {
                continue;
            }
            if through_replaced {
                if let Err(why) = self
                    .replaced_hub_answers(tenant, spoke.hub, principal)
                    .await
                {
                    run.hosts.push(HostRun {
                        node_id: spoke.id.to_string(),
                        error: Some(why),
                        ..HostRun::default()
                    });
                    continue;
                }
            }
            let host = self
                .on_hub(
                    tenant,
                    &spoke,
                    SSH_EDGE_INSTALL,
                    serde_json::json!({ "release": release }),
                    principal,
                )
                .await?;
            run.hosts.push(host);
        }
        run.failed_hosts = run.hosts.iter().filter(|h| !h.ok).count();
        Ok(run)
    }

    /// Leave in `hosts`, those of a release, only the ones `card` named, and
    /// name every other host in `skipped`. Refused when none is left.
    async fn keep_to_card(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        card: &[ApprovedHost],
        hosts: &mut Vec<(NodeId, Result<Spoke, String>)>,
        skipped: &mut Vec<(NodeId, String)>,
    ) -> Result<(), HostStateError> {
        let unread = |e: EdgeRouterError| HostStateError::NoTargets(e.to_string());
        let enrolled = self.resolver.enrolments(tenant).await.map_err(unread)?;
        // One that is not connected is named as off the card when it is.
        for (id, why) in skipped.iter_mut() {
            let host = ResolvedHost::Daemon(*id);
            if let Some(off) = fleet_card::off_card(card, &enrolled, &host) {
                *why = off.to_string();
            }
        }
        hosts.retain(|(id, route)| {
            let host = match route {
                Ok(spoke) => ResolvedHost::Spoke(Box::new(spoke.clone())),
                Err(_) => ResolvedHost::Daemon(*id),
            };
            let off = fleet_card::off_card(card, &enrolled, &host);
            skipped.extend(off.map(|why| (*id, why.to_string())));
            off.is_none()
        });
        let told = hosts.iter().map(|(id, _)| *id);
        let told = told.chain(skipped.iter().map(|(id, _)| *id)).collect();
        let rest = fleet_card::not_told(&self.resolver, tenant, target, card, &told, false);
        skipped.extend(rest.await.map_err(unread)?);
        if hosts.is_empty() {
            let left: Vec<(String, String)> = skipped
                .iter()
                .map(|(id, why)| (id.to_string(), why.clone()))
                .collect();
            return Err(HostStateError::NotApproved(fleet_card::nothing_sent(&left)));
        }
        Ok(())
    }

    /// Wait until `hub`, whose daemon was just replaced, takes a command that
    /// only reads. When it takes none within the limit, the sentence that
    /// says so.
    async fn replaced_hub_answers(
        &self,
        tenant: &TenantId,
        hub: NodeId,
        principal: &HostStatePrincipal,
    ) -> Result<(), String> {
        let limit = tokio::time::Instant::now() + REPLACED_HUB_LIMIT;
        loop {
            let asked = self
                .dispatch_fleet_within(
                    tenant,
                    vec![hub],
                    "host.facts",
                    serde_json::json!({}),
                    crate::domain::host_state::DEFAULT_HOST_CONTEXT,
                    FleetMode::Sequential,
                    FailurePolicy::FailFast,
                    REPLACED_HUB_ANSWER,
                    principal,
                )
                .await;
            let why = match asked.map(|run| run.hosts.into_iter().next()) {
                Ok(Some(host)) if host.ok => return Ok(()),
                Ok(host) => host
                    .and_then(|h| h.error)
                    .unwrap_or_else(|| "it was not reached".into()),
                Err(e) => e.to_string(),
            };
            if tokio::time::Instant::now() + REPLACED_HUB_POLL >= limit {
                return Err(format!(
                    "nothing was sent for this host: the daemon of its hub {hub} was replaced and \
                     took no command within {} seconds ({why}); release this host by its name \
                     once {hub} answers, or once another hub reaches it",
                    REPLACED_HUB_LIMIT.as_secs()
                ));
            }
            tokio::time::sleep(REPLACED_HUB_POLL).await;
        }
    }

    /// The spoke a bootstrap may install on: a spoke of `tenant` that runs
    /// no enrolled edge daemon yet. A host that runs one is refused: a
    /// bootstrap would issue a token the host ignores and replace its
    /// security contexts (ADR-157 Updates, 2026-12-11).
    /// `aegis.edge.daemon.release` replaces an enrolled daemon. Callers
    /// check this before they issue an enrollment token.
    pub async fn bootstrap_target(
        &self,
        tenant: &TenantId,
        spoke_id: &NodeId,
    ) -> Result<Spoke, HostStateError> {
        let spoke = self
            .resolver
            .spokes()
            .get(tenant, spoke_id)
            .await
            .map_err(|e| HostStateError::Unavailable(e.to_string()))?
            .ok_or_else(|| HostStateError::NotFound(format!("spoke {spoke_id}")))?;
        match spoke.daemon {
            Some(daemon) => Err(HostStateError::Enrolled(format!(
                "spoke {} already runs the enrolled edge daemon {daemon}, so it is not \
                 bootstrapped again; replace its daemon with aegis.edge.daemon.release",
                spoke.name
            ))),
            None => Ok(spoke),
        }
    }

    pub async fn bootstrap_spoke(
        &self,
        tenant: &TenantId,
        spoke_id: &NodeId,
        release: &DaemonRelease,
        enrollment_token: &crate::domain::secrets::SensitiveString,
        ssh_hub: bool,
        principal: &HostStatePrincipal,
    ) -> Result<HostRun, HostStateError> {
        let problems = release.problems();
        if !problems.is_empty() {
            return Err(HostStateError::Invalid(problems));
        }
        let spoke = self.bootstrap_target(tenant, spoke_id).await?;
        let host = self
            .on_hub(
                tenant,
                &spoke,
                SSH_EDGE_INSTALL,
                serde_json::json!({
                    "release": release,
                    "enrollment_token": enrollment_token.expose(),
                    "ssh_hub": ssh_hub,
                }),
                principal,
            )
            .await?;
        let enrolled = host
            .report
            .as_ref()
            .and_then(|r| r.pointer("/install/node_id"))
            .and_then(Value::as_str)
            .and_then(|id| NodeId::from_string(id).ok());
        if let (true, Some(daemon)) = (host.ok, enrolled) {
            self.resolver
                .spokes()
                .set_daemon(tenant, &spoke.id, &daemon)
                .await
                .map_err(|e| HostStateError::Unavailable(e.to_string()))?;
        }
        Ok(host)
    }

    /// The spoke entry through which `daemon`'s host is reached now
    /// (ADR-157 Update R3): the ring's effective hub for a ring member.
    async fn route(
        &self,
        tenant: &TenantId,
        daemon: &NodeId,
    ) -> Result<Option<Spoke>, HostStateError> {
        self.resolver
            .route_for_daemon(tenant, daemon)
            .await
            .map_err(|e| HostStateError::Unavailable(e.to_string()))
    }

    /// Read the facts `asked` for (`host.facts`' arguments) on each host
    /// `target` names: an edge by its own daemon, a spoke by its hub. One
    /// host that cannot be read does not stop the others, and one that
    /// nothing reaches is there with the reason. Beside them, the names the
    /// tenant's hosts are known by. Each host has `FACTS_DEADLINE` to
    /// answer, and a second read of the tenant's is refused until this one
    /// has ended.
    ///
    /// The host's own security contexts decide. An edge is asked under
    /// `context`, the caller's; one that declares no such context, as a
    /// managed host does not, is asked under the one host state uses there.
    pub async fn host_facts(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        asked: &Value,
        context: &str,
        principal: &HostStatePrincipal,
    ) -> Result<(Vec<HostRun>, BTreeMap<String, String>), HostStateError> {
        let _turn = self
            .facts_reads
            .begin(tenant)
            .ok_or_else(|| HostStateError::Unavailable(FACTS_READ_RUNNING.to_string()))?;
        let targets = self.targets_of(tenant, target).await?;
        let unreached = self.unreached(tenant, target, &targets).await?;
        let mut daemons = Vec::new();
        let mut hosts = Vec::new();
        for host in targets {
            match host {
                ResolvedHost::Daemon(id) => daemons.push(id),
                ResolvedHost::Spoke(s) if s.daemon == Some(s.hub) => daemons.push(s.hub),
                ResolvedHost::Spoke(s) => hosts.push(
                    self.on_hub(tenant, &s, SSH_HOST_FACTS, asked.clone(), principal)
                        .await?,
                ),
            }
        }
        let managed_context = crate::domain::host_state::DEFAULT_HOST_CONTEXT;
        let (managed, read): (Vec<HostRun>, Vec<HostRun>) = self
            .ask_daemons(tenant, daemons, asked, context, principal)
            .await?
            .into_iter()
            .partition(|h| {
                context != managed_context
                    && h.error
                        .as_deref()
                        .is_some_and(|e| e.contains(UNKNOWN_CONTEXT_REFUSAL))
            });
        hosts.extend(read);
        let managed = managed
            .iter()
            .filter_map(|h| NodeId::from_string(&h.node_id).ok())
            .collect();
        hosts.extend(
            self.ask_daemons(tenant, managed, asked, managed_context, principal)
                .await?,
        );
        let mut hosts: Vec<HostRun> = hosts.into_iter().map(facts_run).collect();
        hosts.extend(unreached.into_iter().map(|(node_id, why)| HostRun {
            node_id,
            error: Some(why),
            ..HostRun::default()
        }));
        Ok((hosts, self.resolver.host_names(tenant).await))
    }

    /// `host.facts` on each of `daemons`, side by side.
    async fn ask_daemons(
        &self,
        tenant: &TenantId,
        daemons: Vec<NodeId>,
        asked: &Value,
        context: &str,
        principal: &HostStatePrincipal,
    ) -> Result<Vec<HostRun>, HostStateError> {
        if daemons.is_empty() {
            return Ok(Vec::new());
        }
        let run = self
            .dispatch_fleet_with(
                tenant,
                daemons,
                "host.facts",
                asked.clone(),
                context,
                FleetMode::Parallel,
                FailurePolicy::ContinueOnError,
                principal,
            )
            .await?;
        let skipped = run.skipped.into_iter().map(|(node_id, why)| HostRun {
            node_id,
            error: Some(why),
            ..HostRun::default()
        });
        Ok(run.hosts.into_iter().chain(skipped).collect())
    }

    /// Run a hub tool for `spoke` on its hub: `extra` and the spoke's access
    /// (its key read for this run) as the arguments. The key, and the
    /// `enrollment_token` where `extra` has one, are scrubbed from what comes
    /// back; the host is the spoke.
    async fn on_hub(
        &self,
        tenant: &TenantId,
        spoke: &Spoke,
        tool: &str,
        mut extra: Value,
        principal: &HostStatePrincipal,
    ) -> Result<HostRun, HostStateError> {
        if spoke.daemon == Some(spoke.hub) {
            return Ok(HostRun {
                node_id: spoke.id.to_string(),
                ok: false,
                report: None,
                error: Some(format!(
                    "spoke {} runs its hub's own daemon; a daemon is never the executor of its own replacement",
                    spoke.name
                )),
                ..HostRun::default()
            });
        }
        let key_name = format!("ssh_key:{}", spoke.name);
        let key = match self.key_for_hub(tenant, &key_name, spoke).await {
            Ok(k) => k,
            Err(e) => {
                return Ok(HostRun {
                    node_id: spoke.id.to_string(),
                    ok: false,
                    report: None,
                    error: Some(e.to_string()),
                    ..HostRun::default()
                })
            }
        };
        extra["spoke"] = spoke_access(spoke, &key);
        let mut secrets = BTreeMap::from([(key_name, key)]);
        if let Some(token) = extra.get("enrollment_token").and_then(Value::as_str) {
            secrets.insert("enrollment_token".to_string(), token.to_string());
        }
        let fleet = self
            .dispatch_fleet(
                tenant,
                vec![spoke.hub],
                tool,
                extra,
                crate::domain::host_state::DEFAULT_HOST_CONTEXT,
                FleetMode::Sequential,
                principal,
            )
            .await?;
        let host = fleet.hosts.into_iter().next().unwrap_or(HostRun {
            node_id: spoke.id.to_string(),
            ok: false,
            report: None,
            error: Some(
                fleet
                    .skipped
                    .first()
                    .map(|(_, why)| why.clone())
                    .unwrap_or_else(|| format!("hub {} was not reached", spoke.hub)),
            ),
            ..HostRun::default()
        });
        Ok(HostRun {
            node_id: spoke.id.to_string(),
            report: host.report.map(|r| redact_secrets(&r, &secrets)),
            error: host.error.map(|e| errors_told::without(e, &secrets)),
            ok: host.ok,
            ..HostRun::default()
        })
    }

    /// Store `fields` at `path` (`path#field` references read them) in the
    /// tenant's own host state store, replacing what was there. Values are
    /// write-only: [`Self::secret_fields`] answers names alone.
    pub async fn put_secret(
        &self,
        tenant: &TenantId,
        path: &str,
        fields: BTreeMap<String, String>,
    ) -> Result<(), HostStateError> {
        let store = self.secret_store_for(path)?;
        if fields.is_empty() {
            return Err(HostStateError::Invalid(vec![
                "a secret needs at least one field".into(),
            ]));
        }
        for name in fields.keys() {
            if crate::domain::host_state::SecretRef::parse(&format!("{path}#{name}")).is_none() {
                return Err(HostStateError::Invalid(vec![format!(
                    "field {name:?} must be letters, digits, '-' or '_'"
                )]));
            }
        }
        let at = host_state_secret_path(tenant, path);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                fields
                    .into_iter()
                    .map(|(k, v)| (k, crate::domain::secrets::SensitiveString::new(v)))
                    .collect(),
                &AccessContext::system("aegis-host-state-service"),
            )
            .await
            .map_err(|_| {
                HostStateError::Unavailable(format!("host-states/{path} could not be written"))
            })
    }

    /// The field names stored at `path`, never their values.
    pub async fn secret_fields(
        &self,
        tenant: &TenantId,
        path: &str,
    ) -> Result<Vec<String>, HostStateError> {
        let store = self.secret_store_for(path)?;
        let at = host_state_secret_path(tenant, path);
        match store
            .read_secret(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("aegis-host-state-service"),
            )
            .await
        {
            Ok(fields) => Ok(fields.into_keys().collect()),
            Err(crate::domain::secrets::SecretsError::SecretNotFound { .. }) => Err(
                HostStateError::NotFound(format!("secret host-states/{path}")),
            ),
            Err(_) => Err(HostStateError::Unavailable(format!(
                "host-states/{path} could not be read"
            ))),
        }
    }

    fn secret_store_for(&self, path: &str) -> Result<&Arc<SecretsManager>, HostStateError> {
        if crate::domain::host_state::SecretRef::parse(&format!("{path}#f")).is_none() {
            return Err(HostStateError::Invalid(vec![format!(
                "{path:?} must be segments of letters, digits, '-', '_' or '.', with no '..'"
            )]));
        }
        self.secrets.as_ref().ok_or_else(|| {
            HostStateError::Unavailable("this orchestrator has no secret store".into())
        })
    }

    /// The values of the secrets `spec` names, read for this run from the
    /// tenant's own store. Held only for the run: they go to the edges in
    /// the sealed command and are scrubbed from every report.
    async fn read_secrets(
        &self,
        tenant: &TenantId,
        spec: &crate::domain::host_state::HostStateSpec,
    ) -> Result<BTreeMap<String, String>, HostStateError> {
        // The paths of its secrets may name a host's value, and are not known
        // before that host's are filled in.
        if !spec.host_vars.is_empty() {
            return Err(HostStateError::Unavailable(
                "this state's secrets are read for one host at a time".into(),
            ));
        }
        let refs = spec.secret_refs();
        let mut values = BTreeMap::new();
        if refs.is_empty() {
            return Ok(values);
        }
        if self.secrets.is_none() {
            return Err(HostStateError::Unavailable(
                "this state names secrets, and this orchestrator has no secret store".into(),
            ));
        }
        for (name, reference) in refs {
            let value = self.read_secret(tenant, &name, &reference).await?;
            values.insert(name, value);
        }
        Ok(values)
    }

    /// `spoke`'s SSH key, named `name` in errors, read for this run and for
    /// its hub. The hub counts as it was enrolled when the spoke was
    /// registered with it: an edge enrolled again may be another machine, so
    /// nothing goes through it until the spoke is registered again.
    async fn key_for_hub(
        &self,
        tenant: &TenantId,
        name: &str,
        spoke: &Spoke,
    ) -> Result<String, HostStateError> {
        let enrolled = self
            .resolver
            .enrolled_at(tenant, &spoke.hub)
            .await
            .map_err(|e| HostStateError::Unavailable(e.to_string()))?;
        if enrolled.is_none_or(|at| at > spoke.created_at) {
            return Err(HostStateError::Unavailable(format!(
                "nothing was sent for spoke {}: its hub {} was enrolled again since the spoke was \
                 registered; if this hub should still reach it, register the spoke again",
                spoke.name, spoke.hub
            )));
        }
        self.read_secret(tenant, name, &spoke.ssh_key_ref()).await
    }

    /// The value of `reference` in the tenant's own store, read for this
    /// run. `name` is how errors name it; no error carries a value.
    async fn read_secret(
        &self,
        tenant: &TenantId,
        name: &str,
        reference: &crate::domain::host_state::SecretRef,
    ) -> Result<String, HostStateError> {
        let Some(store) = &self.secrets else {
            return Err(HostStateError::Unavailable(format!(
                "{name} names a secret, and this orchestrator has no secret store"
            )));
        };
        let path = host_state_secret_path(tenant, &reference.path);
        let fields = store
            .read_secret(
                &path.effective_mount(),
                path.path(),
                &AccessContext::system("aegis-host-state-service"),
            )
            .await
            .map_err(|e| {
                HostStateError::Unavailable(format!(
                    "secret {name} (host-states/{}#{}) could not be read: {}",
                    reference.path,
                    reference.field,
                    match e {
                        crate::domain::secrets::SecretsError::SecretNotFound { .. } =>
                            "it does not exist".to_string(),
                        _ => "the secret store refused or failed".to_string(),
                    }
                ))
            })?;
        let Some(value) = fields.get(&reference.field) else {
            return Err(HostStateError::Unavailable(format!(
                "secret {name}: host-states/{} has no field {}",
                reference.path, reference.field
            )));
        };
        Ok(value.expose().to_string())
    }

    /// Run `tool` with `args` on the edges `target` names, under `context`,
    /// one at a time (stopping at the first failure) or in parallel, for
    /// `principal`. Each edge's structured result comes back as its report,
    /// and what a command printed as its stdout and stderr: bounded, and
    /// without the secrets of the call. A command whose secrets no host would
    /// be sent is refused before any host is asked.
    /// A command or a checkout on a host whose own edge is away goes through
    /// the host's live hub, after the others and one host at a time, and its
    /// record names the hub (ADR-157 clause 29).
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_fleet(
        &self,
        tenant: &TenantId,
        target: &crate::domain::edge::EdgeTarget,
        tool: &str,
        args: Value,
        context: &str,
        mode: FleetMode,
        principal: &HostStatePrincipal,
    ) -> Result<FleetRun, HostStateError> {
        self.invoke_fleet_on(tenant, target, tool, args, context, mode, principal, None)
            .await
    }

    /// [`Self::invoke_fleet`], on the hosts `card` named and no other when a
    /// person approved it. Every other host is named with the reason it got
    /// nothing; refused when no host of the card is left.
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_fleet_on(
        &self,
        tenant: &TenantId,
        target: &crate::domain::edge::EdgeTarget,
        tool: &str,
        args: Value,
        context: &str,
        mode: FleetMode,
        principal: &HostStatePrincipal,
        card: Option<&[ApprovedHost]>,
    ) -> Result<FleetRun, HostStateError> {
        let reach = reach_on_card(&self.resolver, tenant, target, tool, card)
            .await
            .map_err(|e| match e {
                CardRefusal::Unreached(why) => HostStateError::NoTargets(why.to_string()),
                CardRefusal::NotApproved(why) => HostStateError::NotApproved(why),
            })?;
        if reach.own.is_empty() && reach.through.is_empty() {
            return Err(HostStateError::NoTargets(format!("{target:?}")));
        }
        let secrets = errors_told::step_secrets(&args);
        let hosts = reach.own.len() + reach.through.len();
        let answered = AnsweredOutput::new(tool, &args, hosts)
            .map_err(|e| HostStateError::Unavailable(e.to_string()))?;
        let mut run = if reach.own.is_empty() {
            FleetRun {
                fleet_command_id: FleetCommandId::new(),
                hosts: Vec::new(),
                skipped: Vec::new(),
            }
        } else {
            let args = args.clone();
            self.dispatch_fleet(tenant, reach.own, tool, args, context, mode, principal)
                .await?
        };
        for host in &mut run.hosts {
            let error = host.error.take();
            host.error = error.map(|e| errors_told::without_step_secrets(&e, &secrets));
            for stream in [&mut host.stdout, &mut host.stderr] {
                *stream = stream.take().map(|text| answered.stream(&text));
            }
        }
        for spoke in &reach.through {
            if run.hosts.iter().any(|host| !host.ok) {
                let host = spoke.daemon.unwrap_or(spoke.id).to_string();
                let why = "not run: a host before it failed";
                run.skipped.push((host, why.to_string()));
                continue;
            }
            let ran = self
                .run_through_hub(
                    tenant,
                    spoke,
                    tool,
                    &args,
                    context,
                    APPLY_DEADLINE,
                    principal,
                )
                .await;
            let mut host = ran.run;
            if tool == "cmd.run" {
                host.stdout = printed(ran.stdout).map(|text| answered.stream(&text));
                host.stderr = printed(ran.stderr).map(|text| answered.stream(&text));
            }
            run.hosts.push(host);
        }
        let left_out = reach.left_out.into_iter();
        run.skipped
            .extend(left_out.map(|(id, why)| (id.to_string(), why)));
        Ok(run)
    }

    /// Run `tool` with `args` on the `resolved` edges of `tenant`,
    /// stopping at the first failure.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_fleet(
        &self,
        tenant: &TenantId,
        resolved: Vec<NodeId>,
        tool: &str,
        args: Value,
        context: &str,
        mode: FleetMode,
        principal: &HostStatePrincipal,
    ) -> Result<FleetRun, HostStateError> {
        self.dispatch_fleet_with(
            tenant,
            resolved,
            tool,
            args,
            context,
            mode,
            FailurePolicy::FailFast,
            principal,
        )
        .await
    }

    /// Run `tool` with `args` on the `resolved` edges of `tenant` under
    /// `failure`.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_fleet_with(
        &self,
        tenant: &TenantId,
        resolved: Vec<NodeId>,
        tool: &str,
        args: Value,
        context: &str,
        mode: FleetMode,
        failure: FailurePolicy,
        principal: &HostStatePrincipal,
    ) -> Result<FleetRun, HostStateError> {
        self.dispatch_fleet_within(
            tenant,
            resolved,
            tool,
            args,
            context,
            mode,
            failure,
            APPLY_DEADLINE,
            principal,
        )
        .await
    }

    /// Run `tool` with `args` on the `resolved` edges of `tenant` under
    /// `failure`, each edge within `deadline`. A daemon's refusal of an
    /// attested call is reported as [`OLD_DAEMON`]. What a host says of its
    /// failure, and what a command printed, come back as they were sent: the
    /// caller, who knows the call's values, takes them out and cuts both
    /// ([`errors_told`], [`AnsweredOutput`]).
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_fleet_within(
        &self,
        tenant: &TenantId,
        resolved: Vec<NodeId>,
        tool: &str,
        args: Value,
        context: &str,
        mode: FleetMode,
        failure: FailurePolicy,
        deadline: Duration,
        principal: &HostStatePrincipal,
    ) -> Result<FleetRun, HostStateError> {
        let args = crate::application::edge::json_value_to_prost_struct(args)
            .map_err(|e| HostStateError::Invalid(vec![e.to_string()]))?;
        let inv = FleetInvocation {
            fleet_command_id: FleetCommandId::new(),
            tenant_id: tenant.clone(),
            tool_name: tool.to_string(),
            args,
            security_context_name: context.to_string(),
            user_seal_envelope: principal_envelope(principal, tenant, context.to_string()),
            resolved,
            policy: FleetDispatchPolicy {
                mode,
                failure_policy: failure,
                per_target_deadline: deadline,
                ..FleetDispatchPolicy::default()
            },
        };
        let mut inv = inv;
        if matches!(tool, "host.facts" | SSH_HOST_FACTS) {
            let deadline = &mut inv.policy.per_target_deadline;
            *deadline = FACTS_DEADLINE.min(*deadline);
        }
        let fleet_command_id = inv.fleet_command_id;
        let mut events = self.dispatcher.clone().spawn(inv);
        let mut hosts = Vec::new();
        let mut skipped = Vec::new();
        while let Some(ev) = events.recv().await {
            match ev {
                FleetEvent::Started { skipped: s, .. } => {
                    skipped = s.into_iter().map(|(n, why)| (n.to_string(), why)).collect();
                }
                FleetEvent::NodeCompleted {
                    node_id,
                    ok,
                    error_kind,
                    error_message,
                    result,
                    stdout,
                    stderr,
                    ..
                } => {
                    hosts.push(HostRun {
                        node_id: node_id.to_string(),
                        ok,
                        // A command has none, whatever its host sends.
                        report: result.filter(|_| tool != "cmd.run"),
                        stdout: printed(stdout).filter(|_| tool == "cmd.run"),
                        stderr: printed(stderr).filter(|_| tool == "cmd.run"),
                        error: if ok {
                            None
                        } else {
                            Some(
                                error_message
                                    .or(error_kind)
                                    .map(|e| {
                                        if e.contains(OLD_DAEMON_REFUSAL) {
                                            OLD_DAEMON.to_string()
                                        } else {
                                            e
                                        }
                                    })
                                    .unwrap_or_else(|| "failed".into()),
                            )
                        },
                        ..HostRun::default()
                    });
                }
                FleetEvent::Done { .. } | FleetEvent::Cancelled { .. } => break,
                _ => {}
            }
        }
        Ok(FleetRun {
            fleet_command_id,
            hosts,
            skipped,
        })
    }
}

/// A stream of a command, or none where it wrote nothing to it.
fn printed(stream: String) -> Option<String> {
    (!stream.is_empty()).then_some(stream)
}

/// A host's answer to a facts read: an answer with no groups, or a refusal of
/// the tool, comes from a daemon too old for them, a host that did not answer
/// in time says so, and a hub's failure is told in its own words.
fn facts_run(mut host: HostRun) -> HostRun {
    if host.error.as_deref() == Some("timeout") {
        host.error = Some(format!(
            "this host did not answer within {} seconds",
            FACTS_DEADLINE.as_secs()
        ));
        return host;
    }
    let report = host.report.as_ref();
    let unknown_tool = host
        .error
        .as_deref()
        .is_some_and(|e| e.contains(UNKNOWN_TOOL_REFUSAL));
    if unknown_tool || (host.ok && !report.is_some_and(|r| r["groups"].is_object())) {
        host.ok = false;
        host.error = Some(OLD_FACTS.to_string());
    } else if let Some(why) = report.and_then(|r| r["resources"][0]["diff"].as_str()) {
        host.error = Some(why.to_string());
    }
    host.error = host.error.map(errors_told::cut);
    host
}

/// What a hub needs to reach `spoke`: its address, user, pinned host key,
/// and the private key read for this run. Sent only inside the sealed
/// command to the hub, which holds the key in memory for the session. A
/// value that is not a private key is left out; the hub then answers that the
/// spoke's SSH key is not one.
pub fn spoke_access(spoke: &Spoke, private_key: &str) -> Value {
    let private_key = if is_private_key(private_key) {
        private_key
    } else {
        ""
    };
    serde_json::json!({
        "id": spoke.id.to_string(),
        "name": spoke.name,
        "address": spoke.address,
        "port": spoke.port,
        "user": spoke.user,
        "host_key": spoke.host_key.to_line(),
        "private_key": private_key,
        "daemon": spoke.daemon.map(|d| d.to_string()),
    })
}

/// Whether `value` has the form of a private key a hub can read: PEM, or
/// PuTTY's own.
fn is_private_key(value: &str) -> bool {
    value.starts_with("PuTTY-User-Key-File-")
        || value.lines().any(|line| {
            line.trim_start().starts_with("-----BEGIN ") && line.contains(" PRIVATE KEY-----")
        })
}

/// The inner envelope for `principal`: no user token, and the
/// orchestrator's attestation of the principal in its payload (D12).
pub fn principal_envelope(
    principal: &HostStatePrincipal,
    tenant: &TenantId,
    context: String,
) -> SealEnvelope {
    let HostStatePrincipal::Attested {
        principal,
        via,
        reference,
    } = principal;
    let payload = crate::application::edge::json_value_to_prost_struct(serde_json::json!({
        "attestation": { "via": via, "principal": principal, "reference": reference },
    }))
    .ok();
    SealEnvelope {
        user_security_token: String::new(),
        tenant_id: tenant.as_str().to_string(),
        security_context_name: context,
        payload,
        signature: vec![],
    }
}

fn lease() -> Duration {
    CLAIM_LEASE
}

/// A host's `report` with the resources a plan did not send, each in its
/// place in the state's order, and counted in `not_checked`.
fn with_unsent(mut report: Value, left_out: &[(usize, Value)]) -> Value {
    if left_out.is_empty() || !report.is_object() {
        return report;
    }
    let mut resources = match report["resources"].take() {
        Value::Array(resources) => resources,
        _ => Vec::new(),
    };
    for (i, resource) in left_out {
        resources.insert((*i).min(resources.len()), resource.clone());
    }
    report["resources"] = Value::Array(resources);
    let before = report["not_checked"].as_u64().unwrap_or(0);
    report["not_checked"] = (before + left_out.len() as u64).into();
    report
}

fn host_run_of(row: &HostApply) -> HostRun {
    let applied = row.status == HostApplyStatus::Applied;
    HostRun {
        node_id: row.host.clone(),
        ok: applied,
        report: row.report.clone(),
        error: row.error.clone(),
        executor: Some(row.executor.to_string()),
        applied_version: applied.then_some(row.version),
        ..HostRun::default()
    }
}

/// Who a run is for, by name: the attested principal.
pub fn principal_name(principal: &HostStatePrincipal) -> String {
    let HostStatePrincipal::Attested { principal, .. } = principal;
    principal.clone()
}

/// `hosts`' reports with the resources a plan left out, each in its place in
/// the state's order, and counted in `not_checked`.
fn with_left_out(mut hosts: Vec<HostRun>, left_out: &[(usize, Value)]) -> Vec<HostRun> {
    if left_out.is_empty() {
        return hosts;
    }
    let reports = hosts.iter_mut().filter_map(|h| h.report.as_mut());
    for report in reports.filter(|r| r.is_object()) {
        let mut resources = match report["resources"].take() {
            Value::Array(resources) => resources,
            _ => Vec::new(),
        };
        for (i, resource) in left_out {
            resources.insert((*i).min(resources.len()), resource.clone());
        }
        report["resources"] = Value::Array(resources);
        let before = report["not_checked"].as_u64().unwrap_or(0);
        report["not_checked"] = (before + left_out.len() as u64).into();
    }
    hosts
}

/// Say of each file a plan found how it stands to this state. A daemon keeps
/// its records by path, so its own word is right only for a file that the
/// version last applied had. A file that version did not have is
/// `there_already`: an apply would write over something this state did not
/// make. Where no versions were compared, or the daemon kept no record of
/// writing the file, it is `not_known`.
fn name_files(
    host: &mut HostRun,
    resources: &[serde_json::Map<String, Value>],
    compared: &[ComparedVersion],
) {
    let applied = compared
        .iter()
        .find(|c| c.hosts.contains(&host.node_id) && c.not_compared.is_none());
    let report = host.report.as_mut();
    let told = report.and_then(|r| r.get_mut("resources")?.as_array_mut());
    for told in told.into_iter().flatten() {
        let Some(word) = told.get("on_server").filter(|word| *word != "missing") else {
            continue;
        };
        let known = word == "as_last_applied" || word == "changed_since";
        let written = resources.iter().find(|r| r.get("id") == told.get("id"));
        let path = written.and_then(|r| r.get("path")?.as_str());
        let had = applied
            .zip(path)
            .map(|(applied, path)| applied.paths.iter().any(|p| p == path));
        match had {
            Some(true) if known => {}
            Some(false) => told["on_server"] = "there_already".into(),
            _ => told["on_server"] = "not_known".into(),
        }
    }
}

/// Take the word for each file from an apply's `report`: it compares no
/// versions, so nothing says whose record the word is about.
fn without_file_words(report: &mut Value) {
    let told = report.get_mut("resources").and_then(Value::as_array_mut);
    for told in told.into_iter().flatten().filter_map(Value::as_object_mut) {
        told.remove("on_server");
    }
}

fn summarise(
    state: &HostState,
    check: bool,
    id: FleetCommandId,
    hosts: Vec<HostRun>,
    skipped: Vec<(String, String)>,
) -> HostStateRun {
    summarise_as(&state.name, state.version, check, id, hosts, skipped)
}

fn summarise_as(
    name: &str,
    version: i32,
    check: bool,
    id: FleetCommandId,
    hosts: Vec<HostRun>,
    skipped: Vec<(String, String)>,
) -> HostStateRun {
    let changed_hosts = hosts
        .iter()
        .filter(|h| {
            h.report
                .as_ref()
                .and_then(|r| r.get("changed"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
        })
        .count();
    let failed_hosts = hosts.iter().filter(|h| !h.ok).count();
    let not_checked_hosts = hosts
        .iter()
        .filter_map(|h| h.report.as_ref())
        .filter(|r| r.get("not_checked").is_some())
        .count();
    HostStateRun {
        name: name.to_string(),
        version,
        check,
        fleet_command_id: id.0.to_string(),
        hosts,
        skipped,
        summary: None,
        compared: Vec::new(),
        changed_hosts,
        failed_hosts,
        not_checked_hosts,
        apply_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod card_tests;
    mod one_apply_tests;
    mod plan_tests;
    mod taken_up_tests;

    #[test]
    fn an_attestation_travels_in_the_payload_with_no_user_token() {
        let tenant = TenantId::from_string("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let attested = principal_envelope(
            &HostStatePrincipal::Attested {
                principal: "user-1".into(),
                via: "seal_session",
                reference: "exec-1".into(),
            },
            &tenant,
            "host-admin".into(),
        );
        assert!(attested.user_security_token.is_empty());
        assert_eq!(attested.security_context_name, "host-admin");
        let json =
            crate::application::edge::prost_struct_to_json(attested.payload.as_ref().unwrap());
        assert_eq!(json["attestation"]["principal"], "user-1");
        assert_eq!(json["attestation"]["via"], "seal_session");
    }

    // ── ADR-157 D10: a host state applied on a spoke through its hub ──

    use crate::application::edge::dispatch_to_edge::DispatchToEdgeService;
    use crate::application::edge::fleet::FleetRegistry;
    use crate::domain::cluster::NodePeerStatus;
    use crate::domain::edge::{
        EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeGroup,
        EdgeGroupId, EdgeGroupRepoError, EdgeGroupRepository,
    };
    use crate::domain::edge_spoke::{InMemorySpokeRepository, SpokeRegistration, SpokeRepository};
    use crate::domain::host_state::{HostStateManifest, HostStateStatus};
    use crate::infrastructure::aegis_cluster_proto::{edge_command, EdgeCommand, EdgeResult};
    use crate::infrastructure::edge::EdgeConnectionRegistry;
    use std::collections::HashMap;

    mod key_tests;

    const KEY_MARKER: &str =
        "-----BEGIN RSA PRIVATE KEY----- Mk7-spoke-key-marker -----END RSA PRIVATE KEY-----";
    const HOST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO";

    #[derive(Default)]
    struct Edges(parking_lot::Mutex<Vec<EdgeDaemon>>);

    #[async_trait::async_trait]
    impl EdgeDaemonRepository for Edges {
        async fn update_public_key(
            &self,
            _: &crate::domain::shared_kernel::NodeId,
            _: &[u8],
        ) -> anyhow::Result<()> {
            Ok(())
        }
        /// One edge for an id, as in the database: written again with the
        /// same key it stays enrolled since then, with another it is new.
        async fn upsert(&self, e: &EdgeDaemon) -> anyhow::Result<()> {
            let mut edge = e.clone();
            let mut edges = self.0.lock();
            match edges.iter_mut().find(|known| known.node_id == edge.node_id) {
                Some(known) => {
                    if known.public_key == edge.public_key {
                        edge.enrolled_at = known.enrolled_at;
                    }
                    *known = edge;
                }
                None => edges.push(edge),
            }
            Ok(())
        }
        async fn get(&self, id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
            Ok(self.0.lock().iter().find(|e| &e.node_id == id).cloned())
        }
        async fn list_by_tenant(&self, t: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(self
                .0
                .lock()
                .iter()
                .filter(|e| &e.tenant_id == t)
                .cloned()
                .collect())
        }
        async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(self.0.lock().clone())
        }
        async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
            Ok(())
        }
        async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_capabilities(
            &self,
            _: &NodeId,
            _: &EdgeCapabilities,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct NoGroups;

    #[async_trait::async_trait]
    impl EdgeGroupRepository for NoGroups {
        async fn create(&self, _: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
            Ok(())
        }
        async fn get(&self, _: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
            Ok(None)
        }
        async fn list_by_tenant(&self, _: &TenantId) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
            Ok(vec![])
        }
        async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
            Ok(vec![])
        }
        async fn update(&self, _: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
            Ok(())
        }
        async fn delete(&self, _: &EdgeGroupId) -> Result<(), EdgeGroupRepoError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct States(parking_lot::Mutex<Vec<HostState>>);

    #[async_trait::async_trait]
    impl HostStateRepository for States {
        async fn save_version(
            &self,
            tenant: &TenantId,
            yaml: &str,
            manifest: &HostStateManifest,
            by: &str,
        ) -> Result<HostState, RepositoryError> {
            let mut states = self.0.lock();
            let name = manifest.metadata.name.clone();
            let earlier = states
                .iter()
                .filter(|s| &s.tenant_id == tenant && s.name == name)
                .count();
            let state = HostState {
                id: uuid::Uuid::new_v4(),
                tenant_id: tenant.clone(),
                name,
                version: earlier as i32 + 1,
                status: HostStateStatus::Active,
                manifest_yaml: yaml.to_string(),
                manifest: manifest.clone(),
                created_by: by.to_string(),
                created_at: chrono::Utc::now(),
            };
            states.push(state.clone());
            Ok(state)
        }
        async fn get_active(
            &self,
            tenant: &TenantId,
            name: &str,
        ) -> Result<Option<HostState>, RepositoryError> {
            Ok(self
                .0
                .lock()
                .iter()
                .rev()
                .find(|s| &s.tenant_id == tenant && s.name == name)
                .cloned())
        }
        async fn get_version(
            &self,
            tenant: &TenantId,
            name: &str,
            version: i32,
        ) -> Result<Option<HostState>, RepositoryError> {
            Ok(self
                .0
                .lock()
                .iter()
                .find(|s| &s.tenant_id == tenant && s.name == name && s.version == version)
                .cloned())
        }
        async fn list_versions(
            &self,
            tenant: &TenantId,
            name: &str,
        ) -> Result<Vec<crate::domain::state_versions::StateVersion>, RepositoryError> {
            let states = self.0.lock();
            let stored = states
                .iter()
                .rev()
                .filter(|s| &s.tenant_id == tenant && s.name == name);
            Ok(stored.map(Into::into).collect())
        }
        async fn list_active(&self, _: &TenantId) -> Result<Vec<HostState>, RepositoryError> {
            Ok(self.0.lock().clone())
        }
        async fn archive(&self, _: &TenantId, _: &str) -> Result<bool, RepositoryError> {
            Ok(false)
        }
    }

    mod left_out_tests;

    fn hub_edge(tenant: &TenantId, tools: &[&str]) -> EdgeDaemon {
        EdgeDaemon {
            node_id: NodeId::new(),
            tenant_id: tenant.clone(),
            public_key: vec![0; 32],
            capabilities: EdgeCapabilities {
                local_tools: tools.iter().map(|t| t.to_string()).collect(),
                ..EdgeCapabilities::default()
            },
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: "hub".into(),
        }
    }

    mod error_tests;
    mod hub_tests;
    mod step_output_tests;

    struct World {
        service: HostStateService,
        registry: EdgeConnectionRegistry,
        spokes: Arc<InMemorySpokeRepository>,
        edges: Arc<Edges>,
        rings: Arc<crate::domain::edge_ring::InMemoryHubRingRepository>,
    }

    /// A record of the secrets hosts are sent that always has room.
    struct AnySecretIsRecorded;

    #[async_trait::async_trait]
    impl crate::domain::edge_secrets::EdgeSecretLog for AnySecretIsRecorded {
        async fn sending(
            &self,
            _: &crate::domain::edge::Enrolment,
            _: Option<&str>,
            _: &std::collections::BTreeSet<String>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn sent(
            &self,
            _: &TenantId,
            _: &NodeId,
        ) -> anyhow::Result<Vec<crate::domain::edge_secrets::SentSecret>> {
            Ok(vec![])
        }
    }

    mod per_host_tests;

    fn world() -> World {
        let edges = Arc::new(Edges::default());
        let spokes = Arc::new(InMemorySpokeRepository::default());
        let registry = EdgeConnectionRegistry::new();
        let rings = Arc::new(crate::domain::edge_ring::InMemoryHubRingRepository::default());
        let resolver = Arc::new(
            EdgeFleetResolver::new(
                edges.clone(),
                Arc::new(NoGroups),
                registry.clone(),
                spokes.clone(),
            )
            .with_rings(rings.clone()),
        );
        let dispatch = Arc::new(DispatchToEdgeService::new(edges.clone(), registry.clone()));
        dispatch.set_secret_log(Arc::new(AnySecretIsRecorded));
        let dispatcher = Arc::new(FleetDispatcher::new(dispatch, FleetRegistry::new()));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        ));
        World {
            service: HostStateService::new(
                Arc::new(States::default()),
                resolver,
                dispatcher,
                Some(secrets),
            ),
            registry,
            spokes,
            edges,
            rings,
        }
    }

    async fn register_spoke(w: &World, tenant: &TenantId, hub: NodeId) -> Spoke {
        register_spoke_named(w, tenant, hub, "appliance-1").await
    }

    async fn register_spoke_named(w: &World, tenant: &TenantId, hub: NodeId, name: &str) -> Spoke {
        let spoke = SpokeRegistration {
            name: name.into(),
            hub: hub.to_string(),
            address: "10.201.0.9".into(),
            port: Some(2222),
            user: "aegis".into(),
            host_key: HOST_KEY.into(),
            ssh_key: "ssh/appliance-1#private_key".into(),
            tags: vec!["appliance".into()],
            labels: HashMap::new(),
            daemon: None,
        }
        .validate(tenant, "user-1")
        .unwrap();
        w.spokes.create(&spoke).await.unwrap();
        spoke
    }

    fn manifest(target: &str) -> String {
        format!(
            "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  target: {target}\n  resources:\n    - {{ id: motd, kind: file, path: /etc/motd, content: \"hi\\n\" }}\n"
        )
    }

    fn principal() -> HostStatePrincipal {
        HostStatePrincipal::Attested {
            principal: "user-1".into(),
            via: "seal_session",
            reference: "exec-1".into(),
        }
    }

    /// zaru ITEM-818: an edge daemon from before a cmd.run's env, or before a
    /// checkout in parts, would run the one without its env and could not make
    /// the other whole. It is sent neither, and the refusal names the version
    /// it needs.
    #[tokio::test]
    async fn an_edge_that_has_not_declared_support_is_sent_no_step_that_needs_it() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let env = serde_json::json!({ "command": "make", "env_additions": { "T": "1" } });
        let secrets = serde_json::json!({ "command": "make", "secrets": { "a/b#c": "canary" } });
        let part = serde_json::json!({ "dest": "/srv/cut-1", "part": { "first": true } });
        for (tool, args, names) in [
            ("cmd.run", env, "env_additions"),
            ("cmd.run", secrets, "env_additions"),
            ("host.checkout", part, "parts"),
        ] {
            let w = world();
            let old = hub_edge(&tenant, &["shell"]);
            w.edges.upsert(&old).await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
            let _guard = w.registry.register(old.node_id, tx);
            let target = crate::domain::edge::EdgeTarget::Node(old.node_id);
            let by = principal();
            let run = w.service.invoke_fleet(
                &tenant,
                &target,
                tool,
                args,
                "host-admin",
                FleetMode::Sequential,
                &by,
            );
            let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
                .await
                .expect("the step was sent to a daemon that does not support it")
                .unwrap();
            assert!(!run.hosts[0].ok);
            let why = run.hosts[0].error.clone().unwrap();
            assert!(why.contains(names), "{why}");
            assert!(why.contains(env!("CARGO_PKG_VERSION")), "{why}");
            assert!(!why.contains("canary"), "{why}");
            assert!(rx.try_recv().is_err(), "nothing is sent to the edge");
        }
    }

    /// A daemon that declares support is sent the step, and one that does
    /// not is still sent every step that needs none.
    #[tokio::test]
    async fn an_edge_is_sent_the_steps_it_supports() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let env = serde_json::json!({ "command": "make", "env_additions": { "T": "1" } });
        let part = serde_json::json!({ "dest": "/srv/cut-1", "part": { "first": true } });
        let whole = serde_json::json!({ "dest": "/srv/cut-1" });
        for (declared, tool, args) in [
            ("cmd.run/env", "cmd.run", env),
            ("host.checkout/parts", "host.checkout", part),
            ("shell", "host.checkout", whole),
            ("shell", "cmd.run", serde_json::json!({ "command": "make" })),
        ] {
            let w = world();
            let edge = hub_edge(&tenant, &[declared]);
            w.edges.upsert(&edge).await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
            let _guard = w.registry.register(edge.node_id, tx);
            let target = crate::domain::edge::EdgeTarget::Node(edge.node_id);
            let by = principal();
            let run = w.service.invoke_fleet(
                &tenant,
                &target,
                tool,
                args,
                "host-admin",
                FleetMode::Sequential,
                &by,
            );
            tokio::select! {
                run = run => panic!("{tool} was not sent: {run:?}"),
                sent = rx.recv() => assert!(sent.is_some()),
            }
        }
    }

    #[tokio::test]
    async fn a_state_targeting_a_spoke_is_applied_by_its_hub_with_the_key_read_for_the_run() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let hub = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        let hub_id = hub.node_id;
        w.edges.upsert(&hub).await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let _guard = w.registry.register(hub_id, tx);
        let spoke = register_spoke(&w, &tenant, hub_id).await;
        w.service
            .put_secret(
                &tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();
        w.service
            .register(
                &tenant,
                &manifest(&format!("{{ Node: {} }}", spoke.id)),
                "user-1",
            )
            .await
            .unwrap();

        // The hub: answers with a report that (wrongly) echoes the key, to
        // show the orchestrator scrubs it from the run's record.
        let pending = w.registry.pending().clone();
        let hub_side = tokio::spawn(async move {
            let Some(EdgeCommand {
                command: Some(edge_command::Command::InvokeTool(inv)),
            }) = rx.recv().await
            else {
                panic!("the hub was sent no InvokeTool");
            };
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            let report = serde_json::json!({
                "changed": 1, "failed": 0,
                "resources": [{ "id": "motd", "status": "changed", "diff": format!("key {KEY_MARKER}") }],
                "ssh_session": { "spoke": args["spoke"]["name"], "user": args["spoke"]["user"] },
            });
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: true,
                    exit_code: 0,
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: crate::application::edge::json_value_to_prost_struct(report)
                        .ok(),
                    error_kind: String::new(),
                    error_message: String::new(),
                },
            );
            (inv.tool_name, inv.security_context_name, args)
        });

        let run = w
            .service
            .run(&tenant, "motd", false, &principal())
            .await
            .unwrap();
        let (tool, context, args) = hub_side.await.unwrap();
        assert_eq!(tool, "ssh.host.apply");
        assert_eq!(context, "host-admin");
        assert_eq!(args["spoke"]["address"], "10.201.0.9");
        assert_eq!(args["spoke"]["port"], 2222.0);
        assert_eq!(args["spoke"]["user"], "aegis");
        assert_eq!(args["spoke"]["host_key"], HOST_KEY);
        assert_eq!(
            args["spoke"]["private_key"], KEY_MARKER,
            "the hub is sent the key read for this run"
        );
        assert_eq!(args["state"]["resources"][0]["id"], "motd");

        assert_eq!(run.hosts.len(), 1);
        assert_eq!(
            run.hosts[0].node_id,
            spoke.id.to_string(),
            "the host is the spoke"
        );
        assert!(run.hosts[0].ok);
        assert_eq!(run.changed_hosts, 1);
        let record = serde_json::to_string(&run).unwrap();
        assert!(
            !record.contains(KEY_MARKER),
            "the spoke's key appears in the run's record: {record}"
        );
        assert!(record.contains("ssh_session"), "{record}");
    }

    #[tokio::test]
    async fn a_spoke_is_reached_only_through_a_hub_of_its_own_tenant() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let other = TenantId::new("t-0b7d1c2e-0000-4000-8000-000000000001").unwrap();
        let w = world();
        // Another tenant's hub, connected and declaring ssh-hub.
        let foreign_hub = hub_edge(&other, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        w.edges.upsert(&foreign_hub).await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let _g1 = w.registry.register(foreign_hub.node_id, tx);
        // This tenant's own edge, connected, that does not declare ssh-hub.
        let plain = hub_edge(&tenant, &[]);
        w.edges.upsert(&plain).await.unwrap();
        let (tx, _rx2) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let _g2 = w.registry.register(plain.node_id, tx);

        let via_foreign = register_spoke(&w, &tenant, foreign_hub.node_id).await;
        let resolver = &w.service.resolver;
        assert!(
            resolver
                .resolve_hosts(
                    &tenant,
                    &crate::domain::edge::EdgeTarget::Node(via_foreign.id)
                )
                .await
                .is_err(),
            "a spoke whose hub is another tenant's edge is unreachable"
        );
        // The other tenant cannot name this tenant's spoke at all.
        assert!(resolver
            .resolve_hosts(
                &other,
                &crate::domain::edge::EdgeTarget::Node(via_foreign.id)
            )
            .await
            .is_err());
        let hosts = resolver
            .resolve_hosts(&tenant, &crate::domain::edge::EdgeTarget::All)
            .await
            .unwrap();
        assert!(
            hosts.iter().all(|h| matches!(h, ResolvedHost::Daemon(_))),
            "the tenant's spokes are not reached through a foreign hub: {hosts:?}"
        );

        // A hub of this tenant that does not declare ssh-hub reaches no spoke.
        let w2 = world();
        w2.edges.upsert(&plain).await.unwrap();
        let (tx, _rx3) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let _g3 = w2.registry.register(plain.node_id, tx);
        let s = register_spoke(&w2, &tenant, plain.node_id).await;
        assert!(w2
            .service
            .resolver
            .resolve_hosts(&tenant, &crate::domain::edge::EdgeTarget::Node(s.id))
            .await
            .is_err());
    }

    /// A connected hub that answers each InvokeTool with `reply(tool,
    /// args)`, and hands back what it was sent.
    fn fake_hub(
        w: &World,
        hub: NodeId,
        reply: fn(&str, &Value) -> Value,
    ) -> (
        crate::infrastructure::edge::EdgeConnectionGuard,
        tokio::task::JoinHandle<Vec<(String, Value)>>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
        let guard = w.registry.register(hub, tx);
        let pending = w.registry.pending().clone();
        let task =
            tokio::spawn(async move {
                let mut seen = Vec::new();
                while let Some(EdgeCommand {
                    command: Some(edge_command::Command::InvokeTool(inv)),
                }) = rx.recv().await
                {
                    let args =
                        crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
                    let report = reply(&inv.tool_name, &args);
                    seen.push((inv.tool_name.clone(), args));
                    pending.complete(
                        &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                        EdgeResult {
                            ok: true,
                            exit_code: 0,
                            stdout: vec![],
                            stderr: vec![],
                            structured_result:
                                crate::application::edge::json_value_to_prost_struct(report).ok(),
                            error_kind: String::new(),
                            error_message: String::new(),
                        },
                    );
                }
                seen
            });
        (guard, task)
    }

    /// zaru ITEM-821: `cmd.run` has no structured result. One that a host sends
    /// all the same does not reach the answer of the step that ran it.
    #[tokio::test]
    async fn a_structured_result_of_a_command_is_left_out_of_the_steps_answer() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let edge = hub_edge(&tenant, &["shell"]);
        w.edges.upsert(&edge).await.unwrap();
        let (guard, seen) = fake_hub(
            &w,
            edge.node_id,
            |_, _| serde_json::json!({ "all": "x".repeat(3 * 1024 * 1024) }),
        );
        let run = w
            .service
            .invoke_fleet(
                &tenant,
                &crate::domain::edge::EdgeTarget::Node(edge.node_id),
                "cmd.run",
                serde_json::json!({ "command": "make" }),
                "host-admin",
                FleetMode::Sequential,
                &principal(),
            )
            .await
            .unwrap();
        drop(guard);
        assert_eq!(seen.await.unwrap().len(), 1);
        assert!(run.hosts[0].ok);
        let size = format!("{run:?}").len();
        assert!(size < 16 * 1024, "{size} bytes");
    }

    /// A workflow step over every host names the one whose edge is away, and
    /// the hosts that answered are still a success.
    #[tokio::test]
    async fn a_fleet_step_names_the_host_whose_edge_is_away() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let here = hub_edge(&tenant, &["shell"]);
        let away = hub_edge(&tenant, &["shell"]);
        for edge in [&here, &away] {
            w.edges.upsert(edge).await.unwrap();
        }
        let (_guard, _seen) = fake_hub(&w, here.node_id, |_, _| serde_json::json!({}));
        let run = w
            .service
            .invoke_fleet(
                &tenant,
                &crate::domain::edge::EdgeTarget::All,
                "cmd.run",
                serde_json::json!({ "command": "uname" }),
                "host-admin",
                FleetMode::Sequential,
                &principal(),
            )
            .await
            .unwrap();
        assert_eq!(run.hosts.len(), 1, "{run:?}");
        assert!(run.hosts[0].ok, "{run:?}");
        assert_eq!(run.skipped.len(), 1, "{run:?}");
        assert_eq!(run.skipped[0].0, away.node_id.to_string());
        assert!(run.skipped[0].1.contains("own edge is away"), "{run:?}");
    }

    /// ADR-157 clause 29: a workflow step's command on a host whose own edge
    /// is away goes through its live hub, and the step's record names it. A
    /// long session record of a hub is not told.
    #[tokio::test]
    async fn a_steps_command_goes_through_the_live_hub_of_a_host_whose_edge_is_away() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let short: fn(&str, &Value) -> Value =
            |_, _| serde_json::json!({ "all": "left out", "ssh_session": { "spoke": "kept" } });
        let long: fn(&str, &Value) -> Value =
            |_, _| serde_json::json!({ "ssh_session": "x".repeat(1024 * 1024) });
        for (reply, kept) in [(short, true), (long, false)] {
            let w = world();
            let hub = hub_edge(
                &tenant,
                &[
                    crate::domain::edge_spoke::SSH_HUB_CAPABILITY,
                    "ssh.host.run",
                ],
            );
            let member = hub_edge(&tenant, &[]);
            for edge in [&hub, &member] {
                w.edges.upsert(edge).await.unwrap();
            }
            let spoke = register_spoke(&w, &tenant, hub.node_id).await;
            w.spokes
                .set_daemon(&tenant, &spoke.id, &member.node_id)
                .await
                .unwrap();
            w.service
                .put_secret(
                    &tenant,
                    "ssh/appliance-1",
                    [("private_key".to_string(), KEY_MARKER.to_string())].into(),
                )
                .await
                .unwrap();
            let (guard, seen) = fake_hub(&w, hub.node_id, reply);
            let run = w
                .service
                .invoke_fleet(
                    &tenant,
                    &crate::domain::edge::EdgeTarget::Node(member.node_id),
                    "cmd.run",
                    serde_json::json!({ "command": "make" }),
                    "host-admin",
                    FleetMode::Sequential,
                    &principal(),
                )
                .await
                .unwrap();
            drop(guard);
            let seen = seen.await.unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].0, "ssh.host.run");
            assert_eq!(seen[0].1["args"]["command"], "make");
            let host = &run.hosts[0];
            assert!(host.ok, "{host:?}");
            assert_eq!(host.node_id, member.node_id.to_string());
            let route = host.route.as_deref().expect("the record names the route");
            assert!(route.contains(&hub.node_id.to_string()), "{route}");
            let told = format!("{run:?}");
            assert_eq!(told.contains("kept"), kept);
            assert!(!told.contains("left out"), "{told}");
            assert!(told.len() < 16 * 1024, "{} bytes", told.len());
        }
    }

    /// A hub that was enrolled again since the spoke was registered is sent
    /// no command for it, and the host's record says why.
    #[tokio::test]
    async fn a_hub_enrolled_again_is_sent_no_command_for_its_spoke() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let mut hub = hub_edge(
            &tenant,
            &[
                crate::domain::edge_spoke::SSH_HUB_CAPABILITY,
                "ssh.host.run",
            ],
        );
        let member = hub_edge(&tenant, &[]);
        for edge in [&hub, &member] {
            w.edges.upsert(edge).await.unwrap();
        }
        let spoke = register_spoke(&w, &tenant, hub.node_id).await;
        w.spokes
            .set_daemon(&tenant, &spoke.id, &member.node_id)
            .await
            .unwrap();
        hub.public_key = vec![1; 32];
        hub.enrolled_at = chrono::Utc::now() + chrono::Duration::seconds(1);
        w.edges.upsert(&hub).await.unwrap();
        let (guard, seen) = fake_hub(&w, hub.node_id, |_, _| serde_json::json!({}));
        let run = w
            .service
            .invoke_fleet(
                &tenant,
                &crate::domain::edge::EdgeTarget::Node(member.node_id),
                "cmd.run",
                serde_json::json!({ "command": "make" }),
                "host-admin",
                FleetMode::Sequential,
                &principal(),
            )
            .await
            .unwrap();
        drop(guard);
        assert!(seen.await.unwrap().is_empty(), "the hub was asked");
        assert!(!run.hosts[0].ok);
        let why = run.hosts[0].error.as_deref().unwrap();
        assert!(why.contains("enrolled again"), "{why}");
    }

    /// A host state named for a host by its daemon's id is applied through
    /// the host's live hub while that daemon is away, and the run says so.
    /// With the daemon back it is applied by the daemon itself.
    #[tokio::test]
    async fn a_host_whose_own_edge_is_away_is_reached_through_its_live_hub() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let ssh_hub = [crate::domain::edge_spoke::SSH_HUB_CAPABILITY];
        let hub = hub_edge(&tenant, &ssh_hub);
        let member = hub_edge(&tenant, &ssh_hub);
        for edge in [&hub, &member] {
            w.edges.upsert(edge).await.unwrap();
        }
        let spoke = register_spoke(&w, &tenant, hub.node_id).await;
        w.spokes
            .set_daemon(&tenant, &spoke.id, &member.node_id)
            .await
            .unwrap();
        w.service
            .put_secret(
                &tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();
        w.service
            .register(
                &tenant,
                &manifest(&format!("{{ Node: {} }}", member.node_id)),
                "user-1",
            )
            .await
            .unwrap();
        let clean =
            |_: &str, _: &Value| serde_json::json!({ "changed": 0, "failed": 0, "resources": [] });

        let (hub_guard, hub_seen) = fake_hub(&w, hub.node_id, clean);
        for check in [true, false] {
            let run = w
                .service
                .run(&tenant, "motd", check, &principal())
                .await
                .unwrap();
            assert_eq!(run.failed_hosts, 0, "{run:?}");
            assert_eq!(run.hosts[0].node_id, spoke.id.to_string());
            let route = run.hosts[0]
                .route
                .as_deref()
                .expect("the run names its route");
            assert!(route.contains(&hub.node_id.to_string()), "{route}");
            assert!(route.contains(&member.node_id.to_string()), "{route}");
        }

        let (member_guard, member_seen) = fake_hub(&w, member.node_id, clean);
        let run = w
            .service
            .run(&tenant, "motd", true, &principal())
            .await
            .unwrap();
        assert_eq!(run.hosts[0].node_id, member.node_id.to_string());
        assert_eq!(run.hosts[0].route, None);

        drop((hub_guard, member_guard));
        let tools = |seen: Vec<(String, Value)>| -> Vec<String> {
            seen.into_iter().map(|(tool, _)| tool).collect()
        };
        assert_eq!(
            tools(hub_seen.await.unwrap()),
            ["ssh.host.apply", "ssh.host.apply"]
        );
        assert_eq!(tools(member_seen.await.unwrap()), ["host.apply"]);
    }

    /// A target by tag means the hosts whose edges carry it: one whose edge
    /// is away goes through its hub, though its spoke entry has no such tag,
    /// and one that nothing reaches is named, never left out in silence.
    #[tokio::test]
    async fn a_target_by_tag_keeps_the_hosts_whose_edges_are_away() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let ssh_hub = [crate::domain::edge_spoke::SSH_HUB_CAPABILITY];
        let hub = hub_edge(&tenant, &ssh_hub);
        let mut member = hub_edge(&tenant, &ssh_hub);
        let mut alone = hub_edge(&tenant, &ssh_hub);
        for edge in [&mut member, &mut alone] {
            edge.capabilities.tags = vec!["vm".into()];
        }
        for edge in [&hub, &member, &alone] {
            w.edges.upsert(edge).await.unwrap();
        }
        let spoke = register_spoke(&w, &tenant, hub.node_id).await;
        w.spokes
            .set_daemon(&tenant, &spoke.id, &member.node_id)
            .await
            .unwrap();
        w.service
            .put_secret(
                &tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();
        w.service
            .register(
                &tenant,
                &manifest("{ Selector: { tags: [ { Has: vm } ] } }"),
                "user-1",
            )
            .await
            .unwrap();
        let (_guard, _seen) = fake_hub(
            &w,
            hub.node_id,
            |_, _| serde_json::json!({ "changed": 0, "failed": 0, "resources": [] }),
        );

        let run = w
            .service
            .run(&tenant, "motd", true, &principal())
            .await
            .unwrap();
        assert_eq!(run.hosts.len(), 1, "{run:?}");
        assert_eq!(run.hosts[0].node_id, spoke.id.to_string());
        assert!(run.hosts[0].ok, "{run:?}");
        assert_eq!(run.skipped.len(), 1, "{run:?}");
        assert_eq!(run.skipped[0].0, alone.node_id.to_string());
        assert!(run.skipped[0].1.contains("not reached"), "{run:?}");
    }

    /// A target nobody answers is refused in words that help: which hubs
    /// are away, or which spoke of the same host would work.
    #[tokio::test]
    async fn a_target_nobody_answers_names_what_was_tried_and_what_would_work() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let ssh_hub = [crate::domain::edge_spoke::SSH_HUB_CAPABILITY];
        let away = hub_edge(&tenant, &ssh_hub);
        let live = hub_edge(&tenant, &ssh_hub);
        let member = hub_edge(&tenant, &ssh_hub);
        for edge in [&away, &live, &member] {
            w.edges.upsert(edge).await.unwrap();
        }
        let (service, t) = (&w.service, &tenant);
        let refusal = move |id: NodeId| async move {
            service
                .register(t, &manifest(&format!("{{ Node: {id} }}")), "user-1")
                .await
                .unwrap();
            service
                .run(t, "motd", true, &principal())
                .await
                .unwrap_err()
                .to_string()
        };

        let words = refusal(member.node_id).await;
        assert!(words.contains("no spoke entry"), "{words}");

        let through_away = register_spoke_named(&w, &tenant, away.node_id, "via-away").await;
        w.spokes
            .set_daemon(&tenant, &through_away.id, &member.node_id)
            .await
            .unwrap();
        let words = refusal(member.node_id).await;
        assert!(words.contains(&away.node_id.to_string()), "{words}");

        let through_live = register_spoke_named(&w, &tenant, live.node_id, "via-live").await;
        w.spokes
            .set_daemon(&tenant, &through_live.id, &member.node_id)
            .await
            .unwrap();
        let (_guard, _seen) = fake_hub(&w, live.node_id, |_, _| Value::Null);
        let words = refusal(through_away.id).await;
        assert!(words.contains("via-live"), "{words}");
        assert!(words.contains(&through_live.id.to_string()), "{words}");
    }

    const SHA: &str = "6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b";

    fn release() -> DaemonRelease {
        DaemonRelease {
            url: "https://releases.example/aegis-x86_64".into(),
            sha256: SHA.into(),
        }
    }

    #[tokio::test]
    async fn a_daemon_is_released_by_a_different_hub_and_never_by_itself() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let hub = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        w.edges.upsert(&hub).await.unwrap();
        let member = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        w.edges.upsert(&member).await.unwrap();
        let (_guard, seen) = fake_hub(&w, hub.node_id, |_, args| {
            serde_json::json!({
                "changed": 1, "failed": 0, "resources": [],
                "ssh_session": { "hub": "hub", "spoke": args["spoke"]["name"], "echo": args["spoke"]["private_key"] },
            })
        });
        // The member's host is a spoke of the hub, running the member's daemon.
        let mut spoke = register_spoke(&w, &tenant, hub.node_id).await;
        w.spokes
            .set_daemon(&tenant, &spoke.id, &member.node_id)
            .await
            .unwrap();
        spoke.daemon = Some(member.node_id);
        w.service
            .put_secret(
                &tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();

        // Named by its daemon, even though that daemon is not connected.
        let run = w
            .service
            .release_daemons(
                &tenant,
                &EdgeTarget::Node(member.node_id),
                &release(),
                &principal(),
            )
            .await
            .unwrap();
        assert_eq!(run.failed_hosts, 0, "{run:?}");
        assert_eq!(run.hosts[0].node_id, spoke.id.to_string());
        assert!(!serde_json::to_string(&run).unwrap().contains(KEY_MARKER));

        // A daemon with no spoke entry is not replaced at all.
        let lone = w
            .service
            .release_daemons(
                &tenant,
                &EdgeTarget::Node(hub.node_id),
                &release(),
                &principal(),
            )
            .await
            .unwrap();
        assert_eq!(lone.failed_hosts, 1);
        assert!(lone.hosts[0]
            .error
            .as_deref()
            .unwrap()
            .contains("no spoke entry"));

        // A spoke whose daemon is its own hub is refused before any call.
        let mut own = register_spoke_named(&w, &tenant, hub.node_id, "self").await;
        w.spokes
            .set_daemon(&tenant, &own.id, &hub.node_id)
            .await
            .unwrap();
        own.daemon = Some(hub.node_id);
        let refused = w
            .service
            .release_daemons(&tenant, &EdgeTarget::Node(own.id), &release(), &principal())
            .await
            .unwrap();
        assert!(
            refused.hosts[0]
                .error
                .as_deref()
                .unwrap()
                .contains("never the executor of its own replacement"),
            "{refused:?}"
        );

        drop(_guard);
        let sent = seen.await.unwrap();
        assert_eq!(sent.len(), 1, "only the member's release reached the hub");
        assert_eq!(sent[0].0, "ssh.edge.install");
        assert_eq!(sent[0].1["release"]["sha256"], SHA);
        assert_eq!(sent[0].1["spoke"]["daemon"], member.node_id.to_string());
    }

    #[tokio::test]
    async fn with_one_ring_hub_stopped_a_release_replaces_every_live_daemon_through_another_hub() {
        use crate::domain::edge_ring::{HubRingDeclaration, HubRingRepository};
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let mut ids = Vec::new();
        for _ in 0..3 {
            let e = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
            ids.push(e.node_id);
            w.edges.upsert(&e).await.unwrap();
        }
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        // R2: every member is a spoke of every other member's hub.
        for m in [a, b, c] {
            for h in [a, b, c].into_iter().filter(|h| *h != m) {
                let s = register_spoke_named(&w, &tenant, h, &format!("{m}-via-{h}")).await;
                w.spokes.set_daemon(&tenant, &s.id, &m).await.unwrap();
            }
        }
        w.service
            .put_secret(
                &tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();
        let ring = HubRingDeclaration {
            name: "platform".into(),
            members: vec![a.to_string(), b.to_string(), c.to_string()],
            ..Default::default()
        }
        .validate(&tenant, "user-1")
        .unwrap();
        w.rings
            .create(&ring, &ring.initial_health(chrono::Utc::now()))
            .await
            .unwrap();

        // Hub a is stopped, still within the ring's grace: b, whose declared
        // hub is a, is reached through its nearest live predecessor, c.
        let reply = |_: &str, args: &Value| {
            serde_json::json!({
                "changed": 1, "failed": 0, "resources": [],
                "ssh_session": { "spoke": args["spoke"]["name"] },
            })
        };
        let (gb, seen_b) = fake_hub(&w, b, reply);
        let (gc, seen_c) = fake_hub(&w, c, reply);
        let run = w
            .service
            .release_daemons(&tenant, &EdgeTarget::All, &release(), &principal())
            .await
            .unwrap();
        assert_eq!(run.failed_hosts, 0, "{run:?}");
        assert_eq!(run.hosts.len(), 2, "{run:?}");
        assert_eq!(run.skipped.len(), 1, "{run:?}");
        assert_eq!(
            run.skipped[0].0,
            a.to_string(),
            "the stopped hub's daemon is not live"
        );
        drop((gb, gc));
        // A replaced hub is asked whether it answers before it is used.
        let installs = |seen: Vec<(String, Value)>| -> Vec<(String, Value)> {
            seen.into_iter()
                .filter(|(tool, _)| tool == SSH_EDGE_INSTALL)
                .collect()
        };
        let by_b = installs(seen_b.await.unwrap());
        let by_c = installs(seen_c.await.unwrap());
        assert_eq!(by_c.len(), 1, "{by_c:?}");
        assert_eq!(by_c[0].1["spoke"]["daemon"], b.to_string(), "c replaces b");
        assert_eq!(by_b.len(), 1, "{by_b:?}");
        assert_eq!(by_b[0].1["spoke"]["daemon"], c.to_string(), "b replaces c");
        for (hub, sent) in [(b, &by_b), (c, &by_c)] {
            assert!(
                sent.iter()
                    .all(|(_, args)| args["spoke"]["daemon"] != hub.to_string()),
                "no daemon replaces itself"
            );
        }
    }

    /// What each hub of a test ring was sent: the hub, the tool, and whether
    /// it took the command.
    type Sent = Arc<parking_lot::Mutex<Vec<(NodeId, String, bool)>>>;

    /// A ring of three connected hubs. A daemon that is replaced refuses
    /// every command for `silence` from then on, as one does that starts with
    /// no record of the commands it took.
    async fn ring_whose_replaced_daemons_refuse(
        w: &World,
        tenant: &TenantId,
        silence: Duration,
    ) -> (Sent, Vec<crate::infrastructure::edge::EdgeConnectionGuard>) {
        use crate::domain::edge_ring::{HubRingDeclaration, HubRingRepository};
        let mut members = Vec::new();
        for _ in 0..3 {
            let e = hub_edge(tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
            members.push(e.node_id);
            w.edges.upsert(&e).await.unwrap();
        }
        for m in &members {
            for h in members.iter().filter(|h| *h != m) {
                let s = register_spoke_named(w, tenant, *h, &format!("{m}-via-{h}")).await;
                w.spokes.set_daemon(tenant, &s.id, m).await.unwrap();
            }
        }
        w.service
            .put_secret(
                tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();
        let ring = HubRingDeclaration {
            name: "platform".into(),
            members: members.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        }
        .validate(tenant, "user-1")
        .unwrap();
        w.rings
            .create(&ring, &ring.initial_health(chrono::Utc::now()))
            .await
            .unwrap();

        let sent = Sent::default();
        let replaced: Arc<parking_lot::Mutex<HashMap<String, tokio::time::Instant>>> =
            Arc::default();
        let mut guards = Vec::new();
        for hub in members {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
            guards.push(w.registry.register(hub, tx));
            let pending = w.registry.pending().clone();
            let (sent, replaced) = (sent.clone(), replaced.clone());
            tokio::spawn(async move {
                while let Some(EdgeCommand {
                    command: Some(edge_command::Command::InvokeTool(inv)),
                }) = rx.recv().await
                {
                    let args =
                        crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
                    let ok = replaced
                        .lock()
                        .get(&hub.to_string())
                        .is_none_or(|at| at.elapsed() >= silence);
                    if let (true, Some(daemon)) = (ok, args["spoke"]["daemon"].as_str()) {
                        replaced
                            .lock()
                            .insert(daemon.to_string(), tokio::time::Instant::now());
                    }
                    sent.lock().push((hub, inv.tool_name.clone(), ok));
                    let refusal = |words: &str| if ok { String::new() } else { words.to_string() };
                    pending.complete(
                        &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                        EdgeResult {
                            ok,
                            exit_code: 0,
                            stdout: vec![],
                            stderr: vec![],
                            structured_result: None,
                            error_kind: refusal("envelope_invalid"),
                            error_message: refusal("the command may have run before"),
                        },
                    );
                }
            });
        }
        (sent, guards)
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_waits_for_a_replaced_hub_before_it_goes_through_it() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let (sent, _guards) =
            ring_whose_replaced_daemons_refuse(&w, &tenant, Duration::from_secs(60)).await;

        let run = w
            .service
            .release_daemons(&tenant, &EdgeTarget::All, &release(), &principal())
            .await
            .unwrap();

        assert_eq!(run.failed_hosts, 0, "{run:?}");
        assert_eq!(run.hosts.len(), 3, "every member is replaced: {run:?}");
        let installs: Vec<bool> = sent
            .lock()
            .iter()
            .filter(|(_, tool, _)| tool == SSH_EDGE_INSTALL)
            .map(|(_, _, taken)| *taken)
            .collect();
        assert_eq!(installs, [true, true, true], "each is sent once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_stops_with_the_hub_named_when_a_replaced_hub_does_not_come_back() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let (sent, _guards) =
            ring_whose_replaced_daemons_refuse(&w, &tenant, Duration::from_secs(86_400)).await;
        let began = tokio::time::Instant::now();

        let run = w
            .service
            .release_daemons(&tenant, &EdgeTarget::All, &release(), &principal())
            .await
            .unwrap();

        assert_eq!(run.failed_hosts, 1, "{run:?}");
        assert!(
            began.elapsed() < Duration::from_secs(300),
            "the wait has a limit: {:?}",
            began.elapsed()
        );
        let told = run.hosts.last().unwrap().error.clone().unwrap();
        let sent = sent.lock();
        let (hub, _, _) = sent.iter().find(|(_, _, taken)| !taken).unwrap();
        assert!(told.contains(&hub.to_string()), "{told}");
        assert!(told.contains("nothing was sent"), "{told}");
        assert!(
            sent.iter()
                .all(|(_, tool, taken)| *taken || tool != SSH_EDGE_INSTALL),
            "no release is sent through a hub that does not answer: {sent:?}"
        );
    }

    #[tokio::test]
    async fn a_hub_bootstraps_a_spoke_and_the_spoke_records_the_daemon_it_enrolled() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let hub = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        w.edges.upsert(&hub).await.unwrap();
        const NEW: &str = "9b2e3c4d-0000-4000-8000-0000000000aa";
        let (_guard, seen) = fake_hub(&w, hub.node_id, |_, args| {
            serde_json::json!({
                "changed": 1, "failed": 0, "resources": [],
                "install": { "node_id": NEW, "enrolled": true, "echo": args["enrollment_token"] },
            })
        });
        let spoke = register_spoke(&w, &tenant, hub.node_id).await;
        w.service
            .put_secret(
                &tenant,
                "ssh/appliance-1",
                [("private_key".to_string(), KEY_MARKER.to_string())].into(),
            )
            .await
            .unwrap();
        let token =
            crate::domain::secrets::SensitiveString::new("Mk7-enrollment-token-marker".to_string());

        let host = w
            .service
            .bootstrap_spoke(&tenant, &spoke.id, &release(), &token, true, &principal())
            .await
            .unwrap();

        assert!(host.ok, "{host:?}");
        let record = serde_json::to_string(&host).unwrap();
        assert!(!record.contains("Mk7-enrollment-token-marker"), "{record}");
        assert!(!record.contains(KEY_MARKER), "{record}");
        let stored = w.spokes.get(&tenant, &spoke.id).await.unwrap().unwrap();
        assert_eq!(stored.daemon, Some(NodeId::from_string(NEW).unwrap()));
        drop(_guard);
        let sent = seen.await.unwrap();
        assert_eq!(sent[0].1["enrollment_token"], "Mk7-enrollment-token-marker");
        assert_eq!(
            sent[0].1["ssh_hub"], true,
            "the spoke is bootstrapped a hub"
        );
    }

    /// ADR-157 Updates, 2026-12-11, "Finding, not changed": a bootstrap of a
    /// host that already runs an enrolled daemon issued a token the host
    /// ignored and replaced its security contexts. It is refused, and no
    /// hub is asked to install anything; `aegis.edge.daemon.release`
    /// replaces an enrolled daemon.
    #[tokio::test]
    async fn a_spoke_that_already_runs_a_daemon_is_not_bootstrapped_again() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let hub = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        w.edges.upsert(&hub).await.unwrap();
        let member = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
        w.edges.upsert(&member).await.unwrap();
        let (guard, seen) = fake_hub(
            &w,
            hub.node_id,
            |_, _| serde_json::json!({ "changed": 1, "failed": 0, "resources": [] }),
        );
        let spoke = register_spoke(&w, &tenant, hub.node_id).await;
        w.spokes
            .set_daemon(&tenant, &spoke.id, &member.node_id)
            .await
            .unwrap();

        let refused = w
            .service
            .bootstrap_target(&tenant, &spoke.id)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("already runs the enrolled edge daemon")
                && refused.contains("aegis.edge.daemon.release"),
            "{refused}"
        );
        let token = crate::domain::secrets::SensitiveString::new("unused".to_string());
        let again = w
            .service
            .bootstrap_spoke(&tenant, &spoke.id, &release(), &token, true, &principal())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(again, refused);
        drop(guard);
        assert!(
            seen.await.unwrap().is_empty(),
            "no hub was asked to install"
        );
    }

    // ── ADR-157 D6, Placement: a host is never rolled from that host ──

    /// Answers every `host.apply` sent to `node` with one changed resource,
    /// and hands back the tools it was sent once the guard is dropped.
    fn applying_edge(
        w_registry: &EdgeConnectionRegistry,
        node: NodeId,
    ) -> (
        crate::infrastructure::edge::EdgeConnectionGuard,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let guard = w_registry.register(node, tx);
        let pending = w_registry.pending().clone();
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(EdgeCommand {
                command: Some(edge_command::Command::InvokeTool(inv)),
            }) = rx.recv().await
            {
                seen.push(inv.tool_name.clone());
                let report = serde_json::json!({
                    "changed": 1, "failed": 0,
                    "resources": [{ "id": "motd", "status": "changed", "diff": "" }],
                });
                let structured_result =
                    crate::application::edge::json_value_to_prost_struct(report).ok();
                pending.complete(
                    &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                    EdgeResult {
                        ok: true,
                        exit_code: 0,
                        stdout: vec![],
                        stderr: vec![],
                        structured_result,
                        error_kind: String::new(),
                        error_message: String::new(),
                    },
                );
            }
            seen
        });
        (guard, task)
    }

    #[tokio::test]
    async fn an_apply_of_this_nodes_own_host_is_refused_and_nothing_is_sent() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let World {
            service,
            registry,
            edges,
            ..
        } = world();
        let own = hub_edge(&tenant, &[]);
        let own_id = own.node_id;
        edges.upsert(&own).await.unwrap();
        let service = service.with_own_host(own_id);
        let (guard, sent) = applying_edge(&registry, own_id);
        service
            .register(
                &tenant,
                &manifest(&format!("{{ Node: {own_id} }}")),
                "user-1",
            )
            .await
            .unwrap();

        let refused = service
            .check_apply_placement(&tenant, "motd")
            .await
            .expect_err("the state targets this node's own host");
        assert!(matches!(refused, HostStateError::OwnHost(_)), "{refused}");
        let sentence = refused.to_string();
        assert!(
            sentence.contains(&own_id.to_string()) && sentence.contains("never run from that host"),
            "the reason names the host and the rule: {sentence}"
        );

        let refused = service
            .run(&tenant, "motd", false, &principal())
            .await
            .expect_err("an apply of this node's own host is refused");
        assert!(matches!(refused, HostStateError::OwnHost(_)), "{refused}");

        // A plan changes nothing, so it is not refused.
        let plan = service
            .run(&tenant, "motd", true, &principal())
            .await
            .expect("a plan of this node's own host runs");
        assert!(plan.check);
        drop(guard);
        assert_eq!(
            sent.await.unwrap(),
            vec!["host.apply".to_string()],
            "only the plan reached the host; the refused apply sent nothing"
        );
    }

    #[tokio::test]
    async fn an_apply_targeting_another_host_is_applied_from_this_one() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let World {
            service,
            registry,
            edges,
            ..
        } = world();
        let own = hub_edge(&tenant, &[]);
        let other = hub_edge(&tenant, &[]);
        let other_id = other.node_id;
        edges.upsert(&own).await.unwrap();
        edges.upsert(&other).await.unwrap();
        let service = service.with_own_host(own.node_id);
        let (guard, sent) = applying_edge(&registry, other_id);
        service
            .register(
                &tenant,
                &manifest(&format!("{{ Node: {other_id} }}")),
                "user-1",
            )
            .await
            .unwrap();

        service
            .check_apply_placement(&tenant, "motd")
            .await
            .expect("another host is not this node's own");
        let run = service
            .run(&tenant, "motd", false, &principal())
            .await
            .expect("an apply of another host runs");
        assert_eq!(run.failed_hosts, 0);
        drop(guard);
        assert_eq!(sent.await.unwrap(), vec!["host.apply".to_string()]);
    }

    // ── ADR-171: the platform's public values in a state ──

    #[tokio::test]
    async fn a_state_naming_the_trust_bundle_carries_the_platform_root_and_is_refused_without_one()
    {
        const ROOT: &str =
            "-----BEGIN CERTIFICATE-----\nplatform-root\n-----END CERTIFICATE-----\n";
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let World {
            service,
            registry,
            edges,
            ..
        } = world();
        let host = hub_edge(&tenant, &[]);
        let host_id = host.node_id;
        edges.upsert(&host).await.unwrap();
        let manifest = format!(
            "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: trust }}\nspec:\n  target: {{ Node: {host_id} }}\n  resources:\n    - {{ id: bundle, kind: file, path: /etc/aegis-platform/ca.pem, content: \"((platform.trust_bundle))\" }}\n"
        );
        service
            .register(&tenant, &manifest, "user-1")
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let guard = registry.register(host_id, tx);
        let refused = service
            .run(&tenant, "trust", false, &principal())
            .await
            .expect_err("no platform CA, no trust bundle");
        assert!(
            matches!(&refused, HostStateError::Unavailable(r) if r.contains("((platform.trust_bundle))") && r.contains("spec.platform")),
            "{refused}"
        );
        assert!(rx.try_recv().is_err(), "a refused state sends nothing");
        drop(guard);

        let service = service.with_platform_values(
            crate::domain::platform_values::PlatformValues::with_trust_bundle(ROOT.into()),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let _guard = registry.register(host_id, tx);
        let pending = registry.pending().clone();
        let edge = tokio::spawn(async move {
            let Some(EdgeCommand {
                command: Some(edge_command::Command::InvokeTool(inv)),
            }) = rx.recv().await
            else {
                panic!("the host was sent no InvokeTool");
            };
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            let report = serde_json::json!({
                "changed": 1, "failed": 0,
                "resources": [{ "id": "bundle", "status": "changed", "diff": "" }],
            });
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: true,
                    exit_code: 0,
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: crate::application::edge::json_value_to_prost_struct(report)
                        .ok(),
                    error_kind: String::new(),
                    error_message: String::new(),
                },
            );
            args
        });
        let run = service
            .run(&tenant, "trust", false, &principal())
            .await
            .expect("with the platform CA the state applies");
        assert_eq!(run.failed_hosts, 0);
        let args = edge.await.unwrap();
        assert_eq!(args["state"]["resources"][0]["content"], ROOT, "{args}");
    }

    // ── ADR-157 D6, Update of 2026-12-11: an apply split by host ──

    use crate::application::host_apply_handoff::{InMemoryHostApplyStore, MemberHost};

    /// Answers each `host.apply` sent to `node`: the first `fails` with a
    /// failed result, every later one applied. Hands back how many it was
    /// sent once the guard is dropped.
    fn edge_answering(
        registry: &EdgeConnectionRegistry,
        node: NodeId,
        fails: usize,
    ) -> (
        crate::infrastructure::edge::EdgeConnectionGuard,
        tokio::task::JoinHandle<usize>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let guard = registry.register(node, tx);
        let pending = registry.pending().clone();
        let task = tokio::spawn(async move {
            let mut seen = 0;
            while let Some(EdgeCommand {
                command: Some(edge_command::Command::InvokeTool(inv)),
            }) = rx.recv().await
            {
                seen += 1;
                let ok = seen > fails;
                let report = serde_json::json!({ "changed": 1, "failed": if ok { 0 } else { 1 } });
                pending.complete(
                    &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                    EdgeResult {
                        ok,
                        exit_code: if ok { 0 } else { 1 },
                        stdout: vec![],
                        stderr: vec![],
                        structured_result: crate::application::edge::json_value_to_prost_struct(
                            report,
                        )
                        .ok(),
                        error_kind: if ok {
                            String::new()
                        } else {
                            "apply_failed".into()
                        },
                        error_message: if ok {
                            String::new()
                        } else {
                            "a resource failed".into()
                        },
                    },
                );
            }
            seen
        });
        (guard, task)
    }

    /// A secret changes without a new version of the state, so a plan sends no
    /// resource whose check would use one, whatever was applied before. The
    /// command a check guards is not run by a plan, so it may name one.
    #[tokio::test]
    async fn a_plan_leaves_out_a_check_that_names_a_secret_and_says_so() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, sent) = fake_hub(&w, host.node_id, |_, args| {
            let look = |r: &Value| serde_json::json!({ "id": r["id"], "status": "ok", "diff": "" });
            let resources = args["state"]["resources"].as_array().into_iter().flatten();
            let resources: Vec<Value> = resources.map(look).collect();
            serde_json::json!({ "changed": 0, "failed": 0, "resources": resources })
        });
        let yaml = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata: {{ name: motd }}
spec:
  target: {{ Node: {} }}
  secrets: {{ check: "looks#check" }}
  resources:
    - {{ id: unless, kind: command, run: [touch, /a], unless: [sh, -c, "((secret.check))"] }}
    - {{ id: motd, kind: file, path: /etc/motd, content: "((secret.check))" }}
    - {{ id: onlyif, kind: command, run: [touch, /b], onlyif: "test (( secret.check ))" }}
    - {{ id: unit, kind: service, name: "((secret.check))" }}
    - {{ id: run, kind: command, run: [echo, "((secret.check))"], unless: [test, -e, /c] }}
"#,
            host.node_id
        );
        w.service.register(&tenant, &yaml, "user-1").await.unwrap();
        let store = Arc::new(InMemoryHostApplyStore::default());
        let me = member(&w, node(9), node(900), &store);
        for (value, check) in [("first", false), ("second", true)] {
            let fields = [("check".to_string(), value.to_string())];
            w.service
                .put_secret(&tenant, "looks", fields.into())
                .await
                .unwrap();
            let run = me.run(&tenant, "motd", check, &principal()).await.unwrap();
            assert_eq!(run.failed_hosts, 0, "{run:?}");
            if !check {
                continue;
            }
            let report = run.hosts[0].report.as_ref().unwrap();
            let resources = report["resources"].as_array().unwrap();
            let ids: Vec<&str> = resources.iter().filter_map(|r| r["id"].as_str()).collect();
            assert_eq!(ids, ["unless", "motd", "onlyif", "unit", "run"], "{report}");
            for i in [0, 2, 3] {
                assert_eq!(resources[i]["status"], "not_checked", "{report}");
                let diff = resources[i]["diff"].as_str().unwrap();
                assert!(
                    diff.starts_with("not checked: its check names a secret"),
                    "{diff}"
                );
            }
        }

        drop(guard);
        let sent = sent.await.unwrap();
        let ids = |call: &(String, Value)| -> Vec<String> {
            let resources = call.1["state"]["resources"].as_array().unwrap();
            resources
                .iter()
                .map(|r| r["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids(&sent[0]), ["unless", "motd", "onlyif", "unit", "run"]);
        assert_eq!(ids(&sent[1]), ["motd", "run"]);
        // Applied, so approved: the plan of this version may name lines.
        let report = &sent[1].1["state"]["resources"][0]["report"];
        assert_eq!(report["private"], serde_json::json!(["content"]));
        assert_eq!(report["lines"].as_f64(), Some(1.0), "{report}");
        assert_eq!(report["secret_lines"][0].as_f64(), Some(1.0), "{report}");
    }

    /// Before anybody approved a version, its plan says how it differs from
    /// the one each host last applied, and in one word how the host's file is.
    #[tokio::test]
    async fn a_plan_says_what_is_new_since_the_version_last_applied() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, _sent) = fake_hub(&w, host.node_id, |_, args| {
            let look = |r: &Value| {
                serde_json::json!({
                    "id": r["id"], "status": "ok", "diff": "", "on_server": "not_recorded",
                })
            };
            let resources = args["state"]["resources"].as_array().into_iter().flatten();
            let resources: Vec<Value> = resources.map(look).collect();
            serde_json::json!({ "changed": 0, "failed": 0, "resources": resources })
        });
        let yaml = |more: &str| {
            format!(
                "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
                 target: {{ Node: {} }}\n  resources:\n    \
                 - {{ id: motd, kind: file, path: /etc/motd, content: \"a\\n{more}\" }}\n    \
                 - {{ id: other{}, kind: file, path: /etc/other{}, content: x }}\n",
                host.node_id,
                more.len(),
                more.len(),
            )
        };
        let store = Arc::new(InMemoryHostApplyStore::default());
        let me = member(&w, node(9), node(900), &store);
        let words = |run: &HostStateRun| -> Vec<Value> {
            let report = run.hosts[0].report.as_ref().unwrap();
            let resources = report["resources"].as_array().unwrap();
            resources.iter().map(|r| r["on_server"].clone()).collect()
        };

        w.service
            .register(&tenant, &yaml(""), "user-1")
            .await
            .unwrap();
        let first = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        assert_eq!(first.compared.len(), 1);
        assert_eq!(first.compared[0].version, None);
        assert_eq!(first.compared[0].resources[0]["change"], "added");
        assert_eq!(words(&first), ["there_already", "there_already"]);

        me.run(&tenant, "motd", false, &principal()).await.unwrap();
        w.service
            .register(&tenant, &yaml("b"), "user-1")
            .await
            .unwrap();
        let run = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        drop(guard);
        let compared = &run.compared[0];
        assert_eq!(compared.version, Some(1));
        assert_eq!(compared.hosts, [host.node_id.to_string()]);
        assert_eq!(compared.resources[0]["changes"][0]["to"], "b");
        // The first file was applied before; the second is new in this state.
        assert_eq!(words(&run), ["not_known", "there_already"]);
    }

    /// A daemon keeps its records by path, whichever state wrote the file: the
    /// word is this state's only for a file the version last applied had.
    #[tokio::test]
    async fn a_plan_calls_a_file_its_own_only_when_the_state_applied_it() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, _sent) = fake_hub(&w, host.node_id, |_, args| {
            let look = |r: &Value| {
                let word = match r["id"].as_str().unwrap() {
                    "kept" | "taken" => "as_last_applied",
                    "edited" | "moved" => "changed_since",
                    "gone" => "missing",
                    _ => "not_recorded",
                };
                serde_json::json!({ "id": r["id"], "status": "ok", "diff": "", "on_server": word })
            };
            let resources = args["state"]["resources"].as_array().into_iter().flatten();
            let resources: Vec<Value> = resources.map(look).collect();
            serde_json::json!({ "changed": 0, "failed": 0, "resources": resources })
        });
        let yaml = |ids: &[&str]| {
            let file = |id: &&str| {
                format!("    - {{ id: {id}, kind: file, path: \"/etc/((vars.dir))/{id}\", content: x }}\n")
            };
            format!(
                "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
                 target: {{ Node: {} }}\n  vars: {{ dir: app }}\n  resources:\n{}",
                host.node_id,
                ids.iter().map(file).collect::<String>(),
            )
        };
        let store = Arc::new(InMemoryHostApplyStore::default());
        let me = member(&w, node(9), node(900), &store);
        let words = |run: &HostStateRun| -> Vec<Value> {
            let report = run.hosts[0].report.as_ref().unwrap();
            let resources = report["resources"].as_array().unwrap();
            resources.iter().map(|r| r["on_server"].clone()).collect()
        };

        let first = yaml(&["kept", "edited", "old"]);
        w.service.register(&tenant, &first, "user-1").await.unwrap();
        let applied = me.run(&tenant, "motd", false, &principal()).await.unwrap();
        // The words are a plan's: an apply compares no versions.
        assert_eq!(words(&applied), [Value::Null, Value::Null, Value::Null]);

        let second = yaml(&["kept", "edited", "old", "taken", "moved", "new", "gone"]);
        w.service
            .register(&tenant, &second, "user-1")
            .await
            .unwrap();
        let run = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        assert_eq!(
            words(&run),
            [
                "as_last_applied",
                "changed_since",
                "not_known",
                "there_already",
                "there_already",
                "there_already",
                "missing",
            ]
        );

        // A node that keeps no applies compares nothing and claims nothing.
        let run = w
            .service
            .run(&tenant, "motd", true, &principal())
            .await
            .unwrap();
        drop(guard);
        assert!(run.compared.is_empty());
        let mut unknown = ["not_known"; 7];
        unknown[6] = "missing";
        assert_eq!(words(&run), unknown);
    }

    /// Anybody may plan a version nobody approved, so its hosts are not asked
    /// which lines of a file match it.
    #[tokio::test]
    async fn a_plan_of_a_version_not_approved_names_no_lines() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, sent) = fake_hub(&w, host.node_id, |_, args| {
            let id = &args["state"]["resources"][0]["id"];
            serde_json::json!({ "changed": 1, "failed": 0, "resources": [{
                "id": id, "status": "changed", "diff": "content 3 -> 4 bytes; mode 644 -> 600",
                "changes": [{ "what": "content", "change": "changed" }],
                "equal": ["mode"], "took_ms": 3,
            }]})
        });
        let yaml = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata: {{ name: motd }}
spec:
  target: {{ Node: {} }}
  resources:
    - {{ id: motd, kind: file, path: /etc/motd, content: "hey\n" }}
"#,
            host.node_id
        );
        w.service.register(&tenant, &yaml, "user-1").await.unwrap();
        let store = Arc::new(InMemoryHostApplyStore::default());
        let me = member(&w, node(9), node(900), &store);
        let run = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        let told = |run: &HostStateRun| {
            let report = run.hosts[0].report.as_ref().unwrap();
            report["resources"][0].clone()
        };
        assert_eq!(told(&run)["equal"][0], "mode");
        // Nor how long the host's file is, until the version is approved.
        assert_eq!(told(&run)["diff"], "content differs; mode 644 -> 600");
        me.run(&tenant, "motd", false, &principal()).await.unwrap();
        let approved = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        assert_eq!(
            told(&approved)["diff"],
            "content 3 -> 4 bytes; mode 644 -> 600"
        );
        let normal = told(&run.without_detail());
        assert!(normal.get("equal").is_none(), "{normal}");
        assert!(normal.get("took_ms").is_none(), "{normal}");
        assert_eq!(normal["changes"][0]["what"], "content");

        drop(guard);
        let sent = sent.await.unwrap();
        let report = &sent[0].1["state"]["resources"][0]["report"];
        assert!(report.is_object(), "{report}");
        assert!(report.get("lines").is_none(), "{report}");
    }

    /// Nor what a pod has on the host now, but for its images, its network and
    /// whether its containers are there and run.
    #[tokio::test]
    async fn a_plan_of_a_version_not_approved_tells_no_label_a_pod_has_now() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, _sent) = fake_hub(&w, host.node_id, |_, _| {
            serde_json::json!({ "changed": 1, "failed": 0, "resources": [{
                "id": "app", "kind": "pod", "status": "changed", "diff": "label tier of the pod",
                "changes": [
                    { "what": "image", "name": "app", "change": "changed", "from": "app:1", "to": "app:2" },
                    { "what": "label", "name": "tier", "change": "changed", "from": "held-now", "to": "web" },
                ],
            }]})
        });
        let target = format!("{{ Node: {} }}", host.node_id);
        let pod = "\n    - { id: app, kind: pod, name: app, user: aegis, spec: \"kind: Pod\" }\n";
        let yaml = state_with(&target, pod);
        w.service.register(&tenant, &yaml, "user-1").await.unwrap();
        let store = Arc::new(InMemoryHostApplyStore::default());
        let me = member(&w, node(9), node(900), &store);
        let changes = |run: &HostStateRun| {
            let report = run.hosts[0].report.as_ref().unwrap();
            report["resources"][0]["changes"].clone()
        };

        let plan = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        let told = changes(&plan);
        assert_eq!(told[0]["from"], "app:1");
        assert!(told[1].get("from").is_none(), "{told}");
        assert_eq!(told[1]["to"], "web", "what the state declares is told");

        me.run(&tenant, "motd", false, &principal()).await.unwrap();
        let approved = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        drop(guard);
        assert_eq!(changes(&approved)[1]["from"], "held-now");
    }

    fn node(n: u128) -> NodeId {
        NodeId(uuid::Uuid::from_u128(n))
    }

    /// A member: a service sharing the world's stores, on `host`.
    fn member(
        w: &World,
        me: NodeId,
        host: NodeId,
        store: &Arc<InMemoryHostApplyStore>,
    ) -> Arc<HostStateService> {
        Arc::new(
            HostStateService::new(
                w.service.repo.clone(),
                w.service.resolver.clone(),
                w.service.dispatcher.clone(),
                w.service.secrets.clone(),
            )
            .with_own_host(host)
            .with_handoff(store.clone(), me)
            .with_handoff_poll(Duration::from_millis(10)),
        )
    }

    /// A host that finds every resource it was sent in place.
    fn all_in_place(_: &str, args: &Value) -> Value {
        let resources = args["state"]["resources"].as_array().into_iter().flatten();
        let resources: Vec<Value> = resources
            .map(|r| serde_json::json!({ "id": r["id"], "status": "ok", "diff": "in place" }))
            .collect();
        serde_json::json!({ "changed": 0, "failed": 0, "resources": resources })
    }

    fn state_with(target: &str, resources: &str) -> String {
        format!(
            "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  target: {target}\n  resources:{resources}"
        )
    }

    /// The ids `run`'s host `i` answers as not checked.
    fn left_out_of(run: &HostStateRun, i: usize) -> Vec<&str> {
        let resources = run.hosts[i].report.as_ref().unwrap()["resources"].as_array();
        resources
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "not_checked")
            .filter_map(|r| r["id"].as_str())
            .collect()
    }

    const WITH_SECRETS: &str = r#"
    - { id: motd, kind: file, path: /etc/motd, content: "hi" }
    - { id: token, kind: file, path: /etc/token, content: "((secret.token))" }
    - { id: leaf, kind: certificate, pki: pki/issue/web, openbao: "https://bao", role_id: "((secret.role))", secret_id: "((secret.id))", common_name: web, cert_path: /etc/web.crt, key_path: /etc/web.key }
  secrets: { token: "web#token", role: "web#role", id: "web#id" }
"#;

    async fn put_web_secrets(w: &World, tenant: &TenantId) {
        let fields = ["token", "role", "id"].map(|k| (k.to_string(), format!("Mk9-{k}-value")));
        w.service
            .put_secret(tenant, "web", fields.into())
            .await
            .unwrap();
    }

    /// A plan asks nobody, so it hands no secret to a host this version was
    /// never approved for: the file that holds one is named as not checked,
    /// and a certificate is checked without the credentials it is issued with.
    #[tokio::test]
    async fn a_plan_sends_no_secret_to_a_host_its_version_was_not_approved_for() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        put_web_secrets(&w, &tenant).await;
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, sent) = fake_hub(&w, host.node_id, all_in_place);
        let target = format!("{{ Node: {} }}", host.node_id);
        w.service
            .register(&tenant, &state_with(&target, WITH_SECRETS), "user-1")
            .await
            .unwrap();
        let store = Arc::new(InMemoryHostApplyStore::default());

        let run = member(&w, node(9), node(900), &store)
            .run(&tenant, "motd", true, &principal())
            .await
            .unwrap();

        drop(guard);
        let sent = sent.await.unwrap();
        let text = sent[0].1.to_string();
        assert!(!text.contains("Mk9-"), "{text}");
        assert!(text.contains("/etc/web.crt"), "{text}");
        assert_eq!(left_out_of(&run, 0), ["token"]);
        let report = run.hosts[0].report.as_ref().unwrap();
        assert_eq!(
            report["resources"][1]["id"], "token",
            "in the state's order"
        );
    }

    /// After its apply a plan compares the file; a host that joins the target
    /// later was not approved, and no plan sends the value until it is.
    #[tokio::test]
    async fn a_plan_sends_a_secret_once_every_host_of_the_target_was_approved() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        put_web_secrets(&w, &tenant).await;
        let first = hub_edge(&tenant, &[]);
        w.edges.upsert(&first).await.unwrap();
        let (guard_a, sent_a) = fake_hub(&w, first.node_id, all_in_place);
        w.service
            .register(&tenant, &state_with("All", WITH_SECRETS), "user-1")
            .await
            .unwrap();
        let store = Arc::new(InMemoryHostApplyStore::default());
        let me = member(&w, node(9), node(900), &store);
        me.run(&tenant, "motd", false, &principal()).await.unwrap();
        let after = me.run(&tenant, "motd", true, &principal()).await.unwrap();
        assert!(left_out_of(&after, 0).is_empty(), "{after:?}");

        let second = hub_edge(&tenant, &[]);
        w.edges.upsert(&second).await.unwrap();
        let (guard_b, sent_b) = fake_hub(&w, second.node_id, all_in_place);
        let joined = me.run(&tenant, "motd", true, &principal()).await.unwrap();

        drop((guard_a, guard_b));
        let sent_a = sent_a.await.unwrap();
        assert!(sent_a[1].1.to_string().contains("Mk9-token-value"));
        assert!(!sent_a[1].1.to_string().contains("Mk9-id-value"));
        assert!(!sent_a[2].1.to_string().contains("Mk9-"));
        assert!(!sent_b.await.unwrap()[0].1.to_string().contains("Mk9-"));
        for i in [0, 1] {
            assert_eq!(left_out_of(&joined, i), ["token"], "{joined:?}");
        }
    }

    /// A plan reads the files a state names. It names a device or a kernel
    /// file as not checked, however the path is written.
    #[tokio::test]
    async fn a_plan_does_not_read_a_device_or_a_kernel_file() {
        const PATHS: [&str; 8] = [
            "/dev/zero",
            "//dev/zero",
            "/./dev/zero",
            "/etc/../dev/zero",
            "dev/zero",
            "/proc/kcore",
            "/((facts.none|dev))/zero",
            "/etc/((facts.none|../dev/zero))",
        ];
        let mut resources = String::from(
            "\n    - { id: motd, kind: file, path: /etc/motd, content: hi }\n    - { id: gone, kind: file, path: /dev/x, state: absent }",
        );
        for (i, path) in PATHS.iter().enumerate() {
            resources.push_str(&format!(
                "\n    - {{ id: p{i}, kind: file, path: \"{path}\", content: hi }}"
            ));
        }
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let w = world();
        let host = hub_edge(&tenant, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, sent) = fake_hub(&w, host.node_id, all_in_place);
        let target = format!("{{ Node: {} }}", host.node_id);
        w.service
            .register(&tenant, &state_with(&target, &resources), "user-1")
            .await
            .unwrap();

        let run = w
            .service
            .run(&tenant, "motd", true, &principal())
            .await
            .unwrap();

        drop(guard);
        let sent = sent.await.unwrap();
        let ids: Vec<&str> = sent[0].1["state"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, ["motd", "gone"]);
        assert_eq!(left_out_of(&run, 0).len(), PATHS.len(), "{run:?}");
    }

    /// A member's hand-off duty, every 10 ms, until aborted.
    fn draining(m: Arc<HostStateService>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                m.drain_handoffs().await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    }

    struct Platform {
        w: World,
        store: Arc<InMemoryHostApplyStore>,
        hosts: [NodeId; 3],
        members: [NodeId; 3],
    }

    /// Three hosts B, C, A (in target order) and a member on each: the
    /// serving member (node 9) on A; node 7 on B; node 5, the lowest, on C.
    async fn platform(tenant: &TenantId) -> Platform {
        let w = world();
        let mut hosts = [node(0); 3];
        for (i, slot) in hosts.iter_mut().enumerate() {
            let mut e = hub_edge(tenant, &[]);
            e.node_id = node(100 + i as u128);
            *slot = e.node_id;
        }
        // Target order: B, C, then A.
        for id in [hosts[1], hosts[2], hosts[0]] {
            let mut e = hub_edge(tenant, &[]);
            e.node_id = id;
            w.edges.upsert(&e).await.unwrap();
        }
        let store = Arc::new(InMemoryHostApplyStore::default());
        let members = [node(9), node(7), node(5)];
        store.set_members(
            members
                .iter()
                .zip(hosts.iter())
                .map(|(m, h)| MemberHost {
                    node_id: *m,
                    host_edge: *h,
                })
                .collect(),
        );
        w.service
            .register(tenant, &manifest("All"), "user-1")
            .await
            .unwrap();
        Platform {
            w,
            store,
            hosts,
            members,
        }
    }

    #[tokio::test]
    async fn an_all_hosts_apply_hands_the_serving_nodes_own_host_to_the_lowest_member_off_it() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let p = platform(&tenant).await;
        let [a, b, c] = p.hosts;
        let [serving, on_b, on_c] = p.members;
        let edges: Vec<_> = [a, b, c]
            .iter()
            .map(|h| edge_answering(&p.w.registry, *h, 0))
            .collect();
        let me = member(&p.w, serving, a, &p.store);
        let peers = [
            draining(member(&p.w, on_b, b, &p.store)),
            draining(member(&p.w, on_c, c, &p.store)),
        ];

        // Nothing is refused: the serving node's own host goes to a peer.
        me.check_apply_placement(&tenant, "motd").await.unwrap();
        let run = me.run(&tenant, "motd", false, &principal()).await.unwrap();

        assert_eq!(run.failed_hosts, 0, "{run:?}");
        let by_host: HashMap<String, &HostRun> =
            run.hosts.iter().map(|h| (h.node_id.clone(), h)).collect();
        assert_eq!(by_host.len(), 3, "every host is reported: {run:?}");
        assert_eq!(
            by_host[&a.to_string()].executor,
            Some(on_c.to_string()),
            "A is applied by the lowest member off it (node 5 on C), never by A's own node"
        );
        assert_eq!(by_host[&b.to_string()].executor, Some(serving.to_string()));
        assert_eq!(by_host[&c.to_string()].executor, Some(serving.to_string()));
        assert!(run.hosts.iter().all(|h| h.applied_version == Some(1)));
        assert_eq!(
            p.store
                .applied_versions(&tenant, "motd")
                .await
                .unwrap()
                .len(),
            3
        );
        for t in peers {
            t.abort();
        }
        for (guard, sent) in edges {
            drop(guard);
            assert_eq!(sent.await.unwrap(), 1, "each host applied exactly once");
        }
    }

    #[tokio::test]
    async fn with_no_live_member_off_its_host_the_serving_nodes_host_is_reported_not_applied() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let p = platform(&tenant).await;
        let [a, b, c] = p.hosts;
        let [serving, _, _] = p.members;
        // The peers are down: only the serving member is live.
        p.store.set_members(vec![MemberHost {
            node_id: serving,
            host_edge: a,
        }]);
        let edges: Vec<_> = [a, b, c]
            .iter()
            .map(|h| edge_answering(&p.w.registry, *h, 0))
            .collect();
        let me = member(&p.w, serving, a, &p.store);

        let run = me.run(&tenant, "motd", false, &principal()).await.unwrap();

        assert_eq!(run.failed_hosts, 1, "{run:?}");
        let own = run
            .hosts
            .iter()
            .find(|h| h.node_id == a.to_string())
            .expect("the own host is reported, never silently skipped");
        assert!(!own.ok);
        assert!(
            own.error
                .as_deref()
                .unwrap()
                .contains("no live member off it"),
            "{own:?}"
        );
        assert_eq!(own.applied_version, None);
        assert_eq!(
            p.store.applied_versions(&tenant, "motd").await.unwrap(),
            {
                let mut v = vec![(b.to_string(), 1), (c.to_string(), 1)];
                v.sort();
                v
            },
            "the recorded versions are what landed"
        );
        let sent: Vec<usize> = {
            let mut out = Vec::new();
            for (guard, task) in edges {
                drop(guard);
                out.push(task.await.unwrap());
            }
            out
        };
        assert_eq!(sent, vec![0, 1, 1], "nothing reached A; B and C once each");
    }

    /// ADR-157 D6, Placement: a fleet invoke that names this member's own
    /// host is another member's to run while a live member is off every host
    /// it names. One that names every live member's host is nobody's, and
    /// says what to write instead. Asking sends no host anything.
    #[tokio::test]
    async fn a_fleet_invoke_on_this_members_own_host_is_another_members_or_nobodys() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let p = platform(&tenant).await;
        let [a, b, c] = p.hosts;
        let [serving, _, _] = p.members;
        let edges: Vec<_> = [a, b, c]
            .iter()
            .map(|h| edge_answering(&p.w.registry, *h, 0))
            .collect();
        let me = member(&p.w, serving, a, &p.store);

        let other = me.fleet_placement(&tenant, &EdgeTarget::Node(b)).await;
        assert_eq!(other, FleetPlacement::Here);

        let own = me.fleet_placement(&tenant, &EdgeTarget::Node(a)).await;
        let FleetPlacement::Elsewhere(sentence) = own else {
            panic!("a member off A is live: {own:?}");
        };
        assert!(
            sentence.contains(&a.to_string()) && sentence.contains("never run from that host"),
            "the reason names the host and the rule: {sentence}"
        );

        let all = me.fleet_placement(&tenant, &EdgeTarget::All).await;
        let FleetPlacement::Nowhere(sentence) = all else {
            panic!("every member's host is a target: {all:?}");
        };
        assert!(sentence.contains("one by one"), "{sentence}");

        // The peers are down: no member is left to run a step on A.
        p.store.set_members(vec![MemberHost {
            node_id: serving,
            host_edge: a,
        }]);
        let alone = me.fleet_placement(&tenant, &EdgeTarget::Node(a)).await;
        let FleetPlacement::Nowhere(sentence) = alone else {
            panic!("no other member is live: {alone:?}");
        };
        assert!(sentence.contains("only live member"), "{sentence}");

        for (guard, sent) in edges {
            drop(guard);
            assert_eq!(sent.await.unwrap(), 0, "nothing was sent to a host");
        }
    }

    #[tokio::test]
    async fn a_retry_after_a_partial_failure_runs_only_the_hosts_that_did_not_apply() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let p = platform(&tenant).await;
        let [a, b, c] = p.hosts;
        let [serving, on_b, on_c] = p.members;
        // B fails once; C and A apply.
        let (ga, sa) = edge_answering(&p.w.registry, a, 0);
        let (gb, sb) = edge_answering(&p.w.registry, b, 1);
        let (gc, sc) = edge_answering(&p.w.registry, c, 0);
        let me = member(&p.w, serving, a, &p.store);
        let peers = [
            draining(member(&p.w, on_b, b, &p.store)),
            draining(member(&p.w, on_c, c, &p.store)),
        ];

        let first = me
            .apply_split(&tenant, "motd", &principal(), Some("deploy-1"))
            .await
            .unwrap();
        // Target order is B, C, A: B failed, so C and A were not run.
        assert_eq!(first.failed_hosts, 1, "{first:?}");
        assert_eq!(first.hosts.len(), 1);
        assert_eq!(first.skipped.len(), 2, "{first:?}");
        assert!(p
            .store
            .applied_versions(&tenant, "motd")
            .await
            .unwrap()
            .is_empty());

        let retry = me
            .apply_split(&tenant, "motd", &principal(), Some("deploy-1"))
            .await
            .unwrap();
        assert_eq!(
            retry.apply_id, first.apply_id,
            "the same key is the same apply"
        );
        assert_eq!(retry.failed_hosts, 0, "{retry:?}");
        assert_eq!(retry.hosts.len(), 3);

        // A third call with the key re-runs nothing.
        let again = me
            .apply_split(&tenant, "motd", &principal(), Some("deploy-1"))
            .await
            .unwrap();
        assert_eq!(again.failed_hosts, 0);
        assert_eq!(
            p.store
                .applied_versions(&tenant, "motd")
                .await
                .unwrap()
                .len(),
            3
        );
        for t in peers {
            t.abort();
        }
        drop((ga, gb, gc));
        assert_eq!(sb.await.unwrap(), 2, "B: the failure, then the retry");
        assert_eq!(sc.await.unwrap(), 1, "C: once, on the retry");
        assert_eq!(sa.await.unwrap(), 1, "A: once, by its peer, on the retry");
    }

    // ── ADR-157 D10, Update of 2026-12-11: daemons older than the hand-off ──

    /// An edge as a daemon from before the attested hand-off answers: an
    /// inner envelope without a user token is refused as it refuses it, and
    /// anything else applies. Hands back how many commands reached it once
    /// the guard is dropped.
    fn old_daemon(
        registry: &EdgeConnectionRegistry,
        node: NodeId,
    ) -> (
        crate::infrastructure::edge::EdgeConnectionGuard,
        tokio::task::JoinHandle<usize>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(4);
        let guard = registry.register(node, tx);
        let pending = registry.pending().clone();
        let task = tokio::spawn(async move {
            let mut seen = 0;
            while let Some(EdgeCommand {
                command: Some(edge_command::Command::InvokeTool(inv)),
            }) = rx.recv().await
            {
                seen += 1;
                let attested = inv
                    .seal_envelope
                    .as_ref()
                    .is_none_or(|e| e.user_security_token.trim().is_empty());
                let report = serde_json::json!({ "changed": 1, "failed": 0 });
                pending.complete(
                    &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                    EdgeResult {
                        ok: !attested,
                        exit_code: if attested { 1 } else { 0 },
                        stdout: vec![],
                        stderr: vec![],
                        structured_result: (!attested)
                            .then(|| {
                                crate::application::edge::json_value_to_prost_struct(report).ok()
                            })
                            .flatten(),
                        error_kind: if attested {
                            "envelope_invalid".into()
                        } else {
                            String::new()
                        },
                        error_message: if attested {
                            "inner SealEnvelope missing user_security_token".into()
                        } else {
                            String::new()
                        },
                    },
                );
            }
            seen
        });
        (guard, task)
    }

    #[tokio::test]
    async fn a_plan_names_every_host_whose_daemon_cannot_take_an_attested_hand_off() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let p = platform(&tenant).await;
        let [a, b, c] = p.hosts;
        let [serving, _, _] = p.members;
        // B (first in target order) and A run old daemons; C a current one.
        let (ga, sa) = old_daemon(&p.w.registry, a);
        let (gb, sb) = old_daemon(&p.w.registry, b);
        let (gc, sc) = edge_answering(&p.w.registry, c, 0);
        let me = member(&p.w, serving, a, &p.store);

        let plan = me.run(&tenant, "motd", true, &principal()).await.unwrap();

        assert_eq!(plan.failed_hosts, 2, "{plan:?}");
        assert!(
            plan.skipped.is_empty(),
            "a plan reaches every host: {plan:?}"
        );
        let by_host: HashMap<String, &HostRun> =
            plan.hosts.iter().map(|h| (h.node_id.clone(), h)).collect();
        assert_eq!(by_host.len(), 3, "{plan:?}");
        for old in [a, b] {
            let h = by_host[&old.to_string()];
            assert!(!h.ok);
            assert_eq!(h.error.as_deref(), Some(OLD_DAEMON), "{h:?}");
        }
        assert!(by_host[&c.to_string()].ok, "{plan:?}");
        drop((ga, gb, gc));
        assert_eq!(
            (sa.await.unwrap(), sb.await.unwrap(), sc.await.unwrap()),
            (1, 1, 1),
            "the plan asked each host once, as an apply would reach it"
        );
    }

    #[tokio::test]
    async fn an_apply_handed_to_an_old_daemon_refuses_that_host_with_the_plans_sentence() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let p = platform(&tenant).await;
        let [a, b, c] = p.hosts;
        let [serving, on_b, on_c] = p.members;
        // A, the serving member's own host, runs an old daemon; B and C
        // current ones.
        let edges = [
            old_daemon(&p.w.registry, a),
            edge_answering(&p.w.registry, b, 0),
            edge_answering(&p.w.registry, c, 0),
        ];
        let me = member(&p.w, serving, a, &p.store);
        let peers = [
            draining(member(&p.w, on_b, b, &p.store)),
            draining(member(&p.w, on_c, c, &p.store)),
        ];

        let run = me.run(&tenant, "motd", false, &principal()).await.unwrap();

        // B and C are applied by the serving member; A, its own host, is
        // handed off to a peer, and A's old daemon refuses the attested call.
        assert_eq!(run.failed_hosts, 1, "{run:?}");
        for current in [b, c] {
            let h = run
                .hosts
                .iter()
                .find(|h| h.node_id == current.to_string())
                .expect("each host is reported");
            assert!(h.ok, "{h:?}");
        }
        let own = run
            .hosts
            .iter()
            .find(|h| h.node_id == a.to_string())
            .expect("A is reported");
        assert_eq!(own.error.as_deref(), Some(OLD_DAEMON), "{own:?}");
        assert_eq!(own.applied_version, None);
        for t in peers {
            t.abort();
        }
        for (guard, sent) in edges {
            drop(guard);
            assert_eq!(sent.await.unwrap(), 1);
        }
    }

    // ── ADR-157 Update `host-state-from-the-cut-2026-12-22`: a deploy
    // registers the file its cut holds and applies exactly that version ──

    /// H3: a file is registered as the state's next version only when it
    /// differs from the active one, under the update tool's validation.
    #[tokio::test]
    async fn a_file_is_registered_by_content_and_validated_as_an_update() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let World { service, .. } = world();
        let first = manifest("All");
        let refused = service
            .register_unless_active(&tenant, "motd", &first, "user-1")
            .await
            .expect_err("a state not yet registered is not created by a deploy");
        assert!(matches!(refused, HostStateError::NotFound(_)), "{refused}");
        service.register(&tenant, &first, "user-1").await.unwrap();

        let (same, registered) = service
            .register_unless_active(&tenant, "motd", &first, "workflow_run:r")
            .await
            .unwrap();
        assert_eq!((same.version, registered), (1, false));

        let changed = first.replace("hi\\n", "hello\\n");
        let (next, registered) = service
            .register_unless_active(&tenant, "motd", &changed, "workflow_run:r")
            .await
            .unwrap();
        assert_eq!((next.version, registered), (2, true));
        assert_eq!(next.created_by, "workflow_run:r");
        assert_eq!(service.get(&tenant, "motd").await.unwrap().version, 2);

        let other = service
            .register_unless_active(&tenant, "web", &changed, "workflow_run:r")
            .await
            .expect_err("a manifest naming another state is refused");
        assert!(
            other.to_string().contains("metadata.name must be \"web\""),
            "{other}"
        );
        assert!(!other.to_string().contains("motd"), "{other}");
    }

    /// H4: a step applies exactly the version it pinned; a version that
    /// moved before the apply is refused and nothing reaches a host.
    #[tokio::test]
    async fn a_pinned_apply_runs_its_version_and_refuses_one_that_moved() {
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let World {
            service,
            registry,
            edges,
            ..
        } = world();
        let host = hub_edge(&tenant, &[]);
        let host_id = host.node_id;
        edges.upsert(&host).await.unwrap();
        let (guard, sent) = applying_edge(&registry, host_id);
        let target = format!("{{ Node: {host_id} }}");
        let first = service
            .register(&tenant, &manifest(&target), "user-1")
            .await
            .unwrap();
        let pin = HostStatePin::of(&first);

        let run = service
            .run_pinned(&tenant, "motd", false, &principal(), Some(&pin))
            .await
            .expect("the pinned version applies");
        assert_eq!((run.version, run.failed_hosts), (1, 0));

        let moved = manifest(&target).replace("hi\\n", "moved\\n");
        service.register(&tenant, &moved, "user-2").await.unwrap();
        let refused = service
            .run_pinned(&tenant, "motd", false, &principal(), Some(&pin))
            .await
            .expect_err("a version that moved is not applied");
        assert!(matches!(refused, HostStateError::Moved(_)), "{refused}");
        assert!(refused.to_string().contains("version 2"), "{refused}");
        drop(guard);
        assert_eq!(
            sent.await.unwrap(),
            vec!["host.apply".to_string()],
            "only the pinned apply reached the host"
        );
    }
}
