// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Edge Mode Domain (ADR-117)
//!
//! Domain types for the AEGIS Edge Daemon: a user-installed daemon enrolled
//! against a tenant via a short-lived `EnrollmentToken` and reachable via a
//! long-lived `ConnectEdge` bidirectional stream.
//!
//! See ADR-117 and BC-016.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge_enrollment::{MachineChoice, TokenIssuedBy};
use crate::domain::shared_kernel::{NodeId, TenantId};

// ──────────────────────────────────────────────────────────────────────────────
// EdgeCapabilities — daemon-advertised + operator-managed view
// ──────────────────────────────────────────────────────────────────────────────

/// The local tool an edge host advertises when it runs containers for its
/// tenant's isolated runs (ADR-117, Update of 2026-12-23, item 1). A daemon
/// older than the role never does.
pub const EDGE_RUNNER_TOOL: &str = "runner";

/// The local tool a runner advertises when it also runs the services of a
/// run's states (ADR-117, Update of 2026-12-30 on services, item 6). A daemon
/// older than that never does.
pub const EDGE_SERVICES_TOOL: &str = "runner.services";

/// The label in which an edge daemon names the security contexts it holds, as
/// [`security_contexts_label`] writes them. A daemon older than that never
/// does.
pub const SECURITY_CONTEXTS_LABEL: &str = "security-contexts";

/// The value of [`SECURITY_CONTEXTS_LABEL`] for `names`: a JSON list, since a
/// name may hold any character.
pub fn security_contexts_label<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    serde_json::json!(names.into_iter().collect::<Vec<_>>()).to_string()
}

/// Capabilities advertised by an edge daemon (ADR-117 §A).
///
/// `tags` are operator-managed server-side; the daemon never originates them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCapabilities {
    pub os: String,
    pub arch: String,
    pub local_tools: Vec<String>,
    pub mount_points: Vec<String>,
    pub custom_labels: HashMap<String, String>,
    /// Operator-managed flat classifiers. Mutated only via REST/CLI; the daemon's
    /// `CapabilityUpdate` never overwrites this field.
    pub tags: Vec<String>,
}

impl EdgeCapabilities {
    /// The security contexts the host's daemon said it holds when it last
    /// connected; `None` when it did not say. The host's word: it may refuse a
    /// call earlier, and it admits none.
    pub fn security_contexts(&self) -> Option<Vec<String>> {
        serde_json::from_str(self.custom_labels.get(SECURITY_CONTEXTS_LABEL)?).ok()
    }

    /// True iff this capability set satisfies every predicate in `selector`.
    /// AND-semantics across `tools`, `labels`, `tags`, plus `os`/`arch` exact match.
    pub fn satisfies(&self, selector: &EdgeSelector) -> bool {
        if let Some(os) = &selector.os {
            if &self.os != os {
                return false;
            }
        }
        if let Some(arch) = &selector.arch {
            if &self.arch != arch {
                return false;
            }
        }
        // tools: ALL must be present.
        for tool in &selector.tools {
            if !self.local_tools.iter().any(|t| t == tool) {
                return false;
            }
        }
        // labels: AND across LabelMatch.
        for lm in &selector.labels {
            if !lm.matches(&self.custom_labels) {
                return false;
            }
        }
        // tags: AND across TagMatch.
        for tm in &selector.tags {
            if !tm.matches(&self.tags) {
                return false;
            }
        }
        true
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// EdgeSelector / LabelMatch / TagMatch
// ──────────────────────────────────────────────────────────────────────────────

/// Every field is optional in a manifest: an omitted one matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeSelector {
    pub os: Option<String>,
    pub arch: Option<String>,
    pub tools: Vec<String>,
    pub labels: Vec<LabelMatch>,
    pub tags: Vec<TagMatch>,
}

impl EdgeSelector {
    /// Whether this selects by tools or labels, which a host's own daemon
    /// advertises. Its tags are set by its workspace.
    pub fn by_tools_or_labels(&self) -> bool {
        !self.tools.is_empty() || !self.labels.is_empty()
    }

    /// Whether this names a tag that a machine must have. A tag to lack is
    /// none: it fits every machine that was given no tag at all.
    pub fn requires_a_tag(&self) -> bool {
        self.tags.iter().any(|tag| match tag {
            TagMatch::Has(_) => true,
            TagMatch::AnyOf(tags) | TagMatch::AllOf(tags) => !tags.is_empty(),
            TagMatch::NoneOf(_) => false,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelMatch {
    Equals(String, String),
    Exists(String),
    In(String, Vec<String>),
}

impl LabelMatch {
    pub fn matches(&self, labels: &HashMap<String, String>) -> bool {
        match self {
            LabelMatch::Equals(k, v) => labels.get(k).map(|x| x == v).unwrap_or(false),
            LabelMatch::Exists(k) => labels.contains_key(k),
            LabelMatch::In(k, vs) => labels.get(k).map(|x| vs.contains(x)).unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TagMatch {
    Has(String),
    AnyOf(Vec<String>),
    AllOf(Vec<String>),
    NoneOf(Vec<String>),
}

impl TagMatch {
    pub fn matches(&self, tags: &[String]) -> bool {
        match self {
            TagMatch::Has(t) => tags.iter().any(|x| x == t),
            TagMatch::AnyOf(ts) => ts.iter().any(|t| tags.contains(t)),
            TagMatch::AllOf(ts) => ts.iter().all(|t| tags.contains(t)),
            TagMatch::NoneOf(ts) => !ts.iter().any(|t| tags.contains(t)),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// EdgeTarget / EdgeGroup
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EdgeGroupId(pub Uuid);

impl EdgeGroupId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for EdgeGroupId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for EdgeGroupId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeTarget {
    Node(NodeId),
    Group(EdgeGroupId),
    Selector(EdgeSelector),
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeGroup {
    pub id: EdgeGroupId,
    pub tenant_id: TenantId,
    pub name: String,
    pub selector: EdgeSelector,
    pub pinned_members: Vec<NodeId>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

impl EdgeGroup {
    /// Whether `edge` is a member now: a machine of the group's own tenant
    /// that it pins, or that its selector fits.
    pub fn has(&self, edge: &EdgeDaemon) -> bool {
        edge.tenant_id == self.tenant_id
            && (self.pinned_members.contains(&edge.node_id)
                || edge.capabilities.satisfies(&self.selector))
    }

    /// Whether `edge` is a member for runs: one the group pins, or one its
    /// selector fits, where that names a tag the machine must have.
    pub fn has_for_runs(&self, edge: &EdgeDaemon) -> bool {
        self.has(edge)
            && (self.selector.requires_a_tag() || self.pinned_members.contains(&edge.node_id))
    }
}

/// What a change gives an [`EdgeGroup`]; what is `None` stays as it is.
#[derive(Debug, Clone, Default)]
pub struct EdgeGroupChange {
    pub name: Option<String>,
    pub selector: Option<EdgeSelector>,
    pub pinned_members: Option<Vec<NodeId>>,
}

// ──────────────────────────────────────────────────────────────────────────────
// EdgeDaemon (sibling aggregate of NodePeer)
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeConnectionState {
    Connected {
        stream_id: String,
        since: DateTime<Utc>,
    },
    Disconnected {
        since: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeDaemon {
    pub node_id: NodeId,
    pub tenant_id: TenantId,
    pub public_key: Vec<u8>,
    pub capabilities: EdgeCapabilities,
    pub status: NodePeerStatus,
    pub connection: EdgeConnectionState,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub enrolled_at: DateTime<Utc>,
    /// Operator-supplied display label captured at enrollment via Zaru's
    /// friendly-name field (or auto-generated `edge-<short>`). Mutable
    /// post-enrollment via `PATCH /v1/edge/hosts/:id`.
    pub display_name: String,
}

/// One enrolment of an edge host. A machine that runs no builds may enrol again
/// with another key and keep its `node_id`: what was given to it under one
/// enrolment is not for the next. A `node_id` that was revoked is enrolled by
/// nobody again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrolment {
    pub node_id: NodeId,
    pub tenant_id: TenantId,
    pub enrolled_at: DateTime<Utc>,
}

impl EdgeDaemon {
    /// The enrolment this record is of.
    pub fn enrolment(&self) -> Enrolment {
        Enrolment {
            node_id: self.node_id,
            tenant_id: self.tenant_id.clone(),
            enrolled_at: self.enrolled_at,
        }
    }
}

/// Whether an edge may still act (ADR-117 §C; DEC-117 clause 4, DEC-97
/// clause 7, DEC-111 clause 8). A revoked edge keeps its row, since stored
/// tenant state is never removed, and is refused on every call: its
/// envelopes, its key rotation and its held stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeStatus {
    Enrolled,
    Revoked { at: DateTime<Utc> },
}

// ──────────────────────────────────────────────────────────────────────────────
// EnrollmentToken
// ──────────────────────────────────────────────────────────────────────────────

/// Short-lived enrollment JWT. The string is opaque outside the security
/// infrastructure; claims are exposed via [`EnrollmentTokenClaims`] after
/// verification at the application layer.
///
/// A bearer credential: prints redacted, serialises as the bare string.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollmentToken(pub crate::domain::secrets::SensitiveString);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollmentTokenClaims {
    /// Tenant id this token enrolls for.
    pub tid: String,
    /// The name typed for the machine: its display name, never a person.
    pub sub: String,
    /// JWT id; one-time-use, redeemed atomically server-side.
    pub jti: Uuid,
    pub exp: i64,
    pub nbf: i64,
    pub aud: String,
    pub iss: String,
    /// Controller endpoint the daemon should connect to (host:port).
    pub cep: String,
    /// Who had the token issued; `None` when its signer had verified no
    /// caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_by: Option<TokenIssuedBy>,
    /// What they chose for the machine.
    #[serde(flatten)]
    pub machine: MachineChoice,
}

// ──────────────────────────────────────────────────────────────────────────────
// EdgeRouterError
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EdgeRouterError {
    #[error("edge {node_id} unavailable")]
    EdgeUnavailable { node_id: NodeId },
    #[error("no edge matches selector")]
    NoMatchingEdges,
    #[error("edge {node_id} not owned by tenant {tenant}")]
    CrossTenantAccessDenied { node_id: NodeId, tenant: String },
    #[error("edge group {0} not found")]
    GroupNotFound(EdgeGroupId),
    #[error("dispatch deadline {0:?} exceeded")]
    Timeout(std::time::Duration),
    #[error("edge disconnected during dispatch")]
    EdgeDisconnected,
    #[error("require_min_targets={required} but only {available} matched")]
    InsufficientTargets { required: usize, available: usize },
    /// The edge's daemon has not declared that it can run the command, so
    /// the command was not sent (zaru ITEM-818).
    #[error(
        "edge {node_id}'s daemon does not support {}, so nothing was sent to it: update it to the edge daemon of AEGIS {} or later",
        .needs.what(),
        EdgeSupport::VERSION
    )]
    DaemonTooOld { node_id: NodeId, needs: EdgeSupport },
    #[error(transparent)]
    SecretsNotRecorded(#[from] crate::domain::edge_secrets::NotRecorded),
    #[error(transparent)]
    SecretsTooLarge(#[from] crate::domain::workspace_secrets::SecretsTooLarge),
}

/// What an edge daemon must declare, among its advertised `local_tools`,
/// before a command that needs it is sent (zaru ITEM-818). A daemon from
/// before it would take the command and do something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeSupport {
    /// A `cmd.run`'s `env_additions`, and the secrets they name.
    CommandEnv,
    /// A `host.checkout` in parts.
    CheckoutParts,
    /// `ssh.host.run`: a command or a checkout on a spoke, from its hub
    /// (ADR-157 clause 29).
    HostRun,
}

impl EdgeSupport {
    /// Everything a daemon of this build supports.
    pub const ALL: [EdgeSupport; 3] = [
        EdgeSupport::CommandEnv,
        EdgeSupport::CheckoutParts,
        EdgeSupport::HostRun,
    ];

    /// A version whose daemon supports all of [`Self::ALL`]: this build's.
    pub const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    /// How a daemon declares it.
    pub fn declared_as(self) -> &'static str {
        match self {
            EdgeSupport::CommandEnv => "cmd.run/env",
            EdgeSupport::CheckoutParts => "host.checkout/parts",
            EdgeSupport::HostRun => crate::domain::edge_spoke::SSH_HOST_RUN,
        }
    }

    fn what(self) -> &'static str {
        match self {
            EdgeSupport::CommandEnv => "a cmd.run's env_additions",
            EdgeSupport::CheckoutParts => "a host.checkout sent in parts",
            EdgeSupport::HostRun => "a command or a checkout on a spoke (ssh.host.run)",
        }
    }

    /// What a command of `tool` needs, `gives` answering whether its
    /// arguments hold a key.
    pub fn needed_by(tool: &str, gives: impl Fn(&str) -> bool) -> Option<Self> {
        match tool {
            "cmd.run" if gives("env_additions") || gives("secrets") => {
                Some(EdgeSupport::CommandEnv)
            }
            "host.checkout" if gives("part") => Some(EdgeSupport::CheckoutParts),
            crate::domain::edge_spoke::SSH_HOST_RUN => Some(EdgeSupport::HostRun),
            _ => None,
        }
    }
}

/// The refusal of an enrollment for builds under a node id that another key
/// holds. Pipelines and groups name a machine by its node id, so the id stays
/// with its key until somebody has revoked the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This node id is enrolled with another key, and a machine that runs builds keeps its node id and its key until it is revoked. Revoke it among the workspace's edge hosts, run `aegis edge logout` on the host, then enroll it again. It gets a new node id, so change the pipelines and the group pins that name it")]
pub struct NodeHeldByAnotherKey;

/// The refusal of an enrollment under a node id that was revoked, with any key.
/// A revocation ends the node id and every key its host holds, so the host
/// comes back as another node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This key was revoked. Run `aegis edge logout` on the host, then enroll it again")]
pub struct KeyRevoked;

// ──────────────────────────────────────────────────────────────────────────────
// Repository traits
// ──────────────────────────────────────────────────────────────────────────────

#[async_trait::async_trait]
pub trait EdgeDaemonRepository: Send + Sync {
    /// Write the edge as enrolled by nobody known; see [`Self::enroll`].
    async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()>;
    async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>>;
    async fn list_by_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>>;
    /// List every edge daemon across every tenant. Operator-only
    /// cross-tenant aggregation path (ADR-097). Each returned [`EdgeDaemon`]
    /// carries its own `tenant_id`; callers MUST surface it.
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>>;
    async fn update_status(&self, node_id: &NodeId, status: NodePeerStatus) -> anyhow::Result<()>;
    /// Atomically stamp `last_heartbeat_at = NOW()` and force `status = active`
    /// for `node_id`. Called from the bidi `ConnectEdge` stream every time the
    /// daemon emits a `Heartbeat` event so the operator UX can show a live
    /// "last seen" timestamp and never report a stale `unhealthy` status while
    /// the stream is open. Combining the two updates is intentional — the
    /// existence of an inbound heartbeat is the canonical evidence that the
    /// daemon is alive.
    async fn record_heartbeat(&self, node_id: &NodeId) -> anyhow::Result<()>;
    /// Replace the tags of an edge that runs no builds; those of one that does
    /// are its enrollment's, and the write is refused.
    async fn update_tags(&self, node_id: &NodeId, tags: &[String]) -> anyhow::Result<()>;
    async fn update_display_name(&self, node_id: &NodeId, display_name: &str)
        -> anyhow::Result<()>;
    async fn update_capabilities(
        &self,
        node_id: &NodeId,
        capabilities: &EdgeCapabilities,
    ) -> anyhow::Result<()>;
    /// Replace the edge's public key alone. A key rotation (and a token
    /// refresh, which is one) writes nothing else: the daemon's Hello may
    /// have stored new capabilities since the rotation read the edge.
    async fn update_public_key(&self, node_id: &NodeId, public_key: &[u8]) -> anyhow::Result<()>;
    async fn delete(&self, node_id: &NodeId) -> anyhow::Result<()>;

    // Revocation (ADR-117 §C; DEC-117 clauses 4 and 6, DEC-97 clause 7,
    // DEC-111 clause 8). The defaults serve stores that keep no revocation
    // record, the in-memory test doubles: a present row is enrolled, revoking
    // removes it, a rotation replaces the key alone and nothing is
    // blacklisted. The Postgres store keeps the row, marks it and keeps the
    // blacklist.

    /// An enrollment: the edge and, in the same write, who had its token
    /// issued and whether the token was made for a machine that runs builds,
    /// so that no key is ever held under another's name or choice. Refused with
    /// [`NodeHeldByAnotherKey`] where another key holds the node and either
    /// enrollment is for builds, and with [`KeyRevoked`] where the node was
    /// revoked. A node that is enrolled with another key leaves the pinned
    /// members of its workspace's groups in the same write. The default serves the same doubles: it keeps
    /// neither and refuses nothing.
    async fn enroll(
        &self,
        edge: &EdgeDaemon,
        by: Option<&TokenIssuedBy>,
        runs_builds: bool,
    ) -> anyhow::Result<()> {
        let _ = (by, runs_builds);
        self.upsert(edge).await
    }

    /// Whether `node_id` is enrolled with a token made for a machine that runs
    /// its workspace's builds (DEC-117 clause 10). The host has a say of its
    /// own: it runs them only while it also declares [`EDGE_RUNNER_TOOL`].
    async fn runs_builds(&self, node_id: &NodeId) -> anyhow::Result<bool> {
        let _ = node_id;
        Ok(false)
    }

    /// Who had the token issued that `node_id` is enrolled with; `None` when
    /// it is not enrolled, or when that is not known.
    async fn enrolled_by(&self, node_id: &NodeId) -> anyhow::Result<Option<TokenIssuedBy>> {
        let _ = node_id;
        Ok(None)
    }

    /// The machines of `tenant_id` that [`Self::runs_builds`] holds for. The
    /// default serves in-memory test doubles; the Postgres store reads them
    /// all at once.
    async fn registered_for_builds(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<NodeId>> {
        let mut registered = Vec::new();
        for edge in self.list_by_tenant(tenant_id).await? {
            if self.runs_builds(&edge.node_id).await? {
                registered.push(edge.node_id);
            }
        }
        Ok(registered)
    }

    /// The edge's status; `None` when no row exists.
    async fn edge_status(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeStatus>> {
        Ok(self.get(node_id).await?.map(|_| EdgeStatus::Enrolled))
    }

    /// Revoke the edge: mark it [`EdgeStatus::Revoked`], keeping its row, and
    /// blacklist every token issued to it until `tokens_valid_until`, the
    /// latest any of them can expire. A revoked edge leaves `get` and the
    /// lists.
    async fn revoke(
        &self,
        node_id: &NodeId,
        tokens_valid_until: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let _ = tokens_valid_until;
        self.delete(node_id).await
    }

    /// A key rotation: in one write, replace `old_public_key`, which signed
    /// the rotation, by `public_key` and blacklist the token the rotation was
    /// presented with (`old_token_id`) until it expires. An empty
    /// `old_token_id`, a rotation that presented no token, blacklists nothing.
    /// Refused for an edge that is not enrolled with `old_public_key`.
    async fn rotate_key(
        &self,
        node_id: &NodeId,
        old_public_key: &[u8],
        public_key: &[u8],
        old_token_id: &str,
        old_token_expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let _ = (old_public_key, old_token_id, old_token_expires_at);
        self.update_public_key(node_id, public_key).await
    }

    /// True when the token `token_id` of `node_id` is blacklisted: that token
    /// itself, or every token of a revoked edge, until it expires.
    async fn is_token_blacklisted(&self, node_id: &NodeId, token_id: &str) -> anyhow::Result<bool> {
        let _ = (node_id, token_id);
        Ok(false)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EnrollmentTokenError {
    #[error("token already redeemed")]
    AlreadyRedeemed,
    #[error("token not found")]
    NotFound,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[async_trait::async_trait]
pub trait EnrollmentTokenRepository: Send + Sync {
    /// Atomically record the enrollment. Returns `Err(AlreadyRedeemed)` if
    /// the JTI was previously inserted.
    async fn redeem(
        &self,
        jti: Uuid,
        tenant_id: &TenantId,
        issued_to: &str,
        exp: DateTime<Utc>,
    ) -> Result<(), EnrollmentTokenError>;
}

#[derive(Debug, thiserror::Error)]
pub enum EdgeGroupRepoError {
    #[error("group with name already exists for tenant")]
    GroupExists,
    #[error("group not found")]
    NotFound,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[async_trait::async_trait]
pub trait EdgeGroupRepository: Send + Sync {
    async fn create(&self, group: &EdgeGroup) -> Result<(), EdgeGroupRepoError>;
    async fn get(&self, id: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError>;
    async fn list_by_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError>;
    /// The tenant's group of this name. The default serves in-memory test
    /// doubles; the Postgres store reads the one row.
    async fn get_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
        let groups = self.list_by_tenant(tenant_id).await?;
        Ok(groups.into_iter().find(|group| group.name == name))
    }
    /// List every edge group across every tenant. Operator-only
    /// cross-tenant aggregation path (ADR-097).
    async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError>;
    async fn update(&self, group: &EdgeGroup) -> Result<(), EdgeGroupRepoError>;
    /// Write what `change` gives, and answer the group as it is then. A store
    /// that others write to does it in one write, so that a part not given
    /// keeps what another writer has just stored. The default serves the
    /// in-memory test doubles: it reads the group and writes it whole.
    async fn amend(
        &self,
        id: &EdgeGroupId,
        change: &EdgeGroupChange,
    ) -> Result<EdgeGroup, EdgeGroupRepoError> {
        let mut group = self.get(id).await?.ok_or(EdgeGroupRepoError::NotFound)?;
        if let Some(name) = &change.name {
            group.name = name.clone();
        }
        if let Some(selector) = &change.selector {
            group.selector = selector.clone();
        }
        if let Some(pinned) = &change.pinned_members {
            group.pinned_members = pinned.clone();
        }
        self.update(&group).await?;
        Ok(group)
    }
    async fn delete(&self, id: &EdgeGroupId) -> Result<(), EdgeGroupRepoError>;
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_token_debug_does_not_print_the_token_and_serde_is_unchanged() {
        const FIXTURE: &str = r#""Mk7-edge-enrollment-token-marker""#;
        let token: EnrollmentToken = serde_json::from_str(FIXTURE).unwrap();
        let printed = format!("{token:?}");
        assert!(
            !printed.contains("Mk7-edge-enrollment-token-marker"),
            "EnrollmentToken's Debug printed the token: {printed}"
        );
        assert_eq!(serde_json::to_string(&token).unwrap(), FIXTURE);
    }

    fn caps_with(
        os: &str,
        arch: &str,
        tools: &[&str],
        labels: &[(&str, &str)],
        tags: &[&str],
    ) -> EdgeCapabilities {
        EdgeCapabilities {
            os: os.to_string(),
            arch: arch.to_string(),
            local_tools: tools.iter().map(|s| s.to_string()).collect(),
            mount_points: vec![],
            custom_labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn satisfies_os_arch_tools_and() {
        let caps = caps_with("linux", "x86_64", &["docker", "kubectl"], &[], &[]);
        let sel = EdgeSelector {
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            tools: vec!["docker".into()],
            ..Default::default()
        };
        assert!(caps.satisfies(&sel));

        let sel_bad_os = EdgeSelector {
            os: Some("darwin".into()),
            ..Default::default()
        };
        assert!(!caps.satisfies(&sel_bad_os));

        let sel_missing_tool = EdgeSelector {
            tools: vec!["helm".into()],
            ..Default::default()
        };
        assert!(!caps.satisfies(&sel_missing_tool));
    }

    #[test]
    fn label_match_variants() {
        let caps = caps_with(
            "linux",
            "x86_64",
            &[],
            &[("region", "us"), ("gpu", "rtx-4090")],
            &[],
        );
        assert!(caps.satisfies(&EdgeSelector {
            labels: vec![LabelMatch::Equals("region".into(), "us".into())],
            ..Default::default()
        }));
        assert!(!caps.satisfies(&EdgeSelector {
            labels: vec![LabelMatch::Equals("region".into(), "eu".into())],
            ..Default::default()
        }));
        assert!(caps.satisfies(&EdgeSelector {
            labels: vec![LabelMatch::Exists("gpu".into())],
            ..Default::default()
        }));
        assert!(!caps.satisfies(&EdgeSelector {
            labels: vec![LabelMatch::Exists("missing".into())],
            ..Default::default()
        }));
        assert!(caps.satisfies(&EdgeSelector {
            labels: vec![LabelMatch::In(
                "region".into(),
                vec!["us".into(), "eu".into()]
            )],
            ..Default::default()
        }));
    }

    #[test]
    fn tag_match_variants() {
        let caps = caps_with("linux", "x86_64", &[], &[], &["prod", "db-host"]);
        assert!(caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::Has("prod".into())],
            ..Default::default()
        }));
        assert!(caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::AnyOf(vec!["x".into(), "prod".into()])],
            ..Default::default()
        }));
        assert!(!caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::AnyOf(vec!["x".into(), "y".into()])],
            ..Default::default()
        }));
        assert!(caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::AllOf(vec!["prod".into(), "db-host".into()])],
            ..Default::default()
        }));
        assert!(!caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::AllOf(vec!["prod".into(), "x".into()])],
            ..Default::default()
        }));
        assert!(caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::NoneOf(vec!["staging".into()])],
            ..Default::default()
        }));
        assert!(!caps.satisfies(&EdgeSelector {
            tags: vec![TagMatch::NoneOf(vec!["prod".into()])],
            ..Default::default()
        }));
    }

    /// A label an owner wrote in words is no list, so it says nothing.
    #[test]
    fn a_host_says_which_security_contexts_it_holds_or_says_nothing() {
        let said = |label: Option<&str>| {
            let labels: Vec<(&str, &str)> = label
                .map(|label| (SECURITY_CONTEXTS_LABEL, label))
                .into_iter()
                .collect();
            caps_with("linux", "x86_64", &[], &labels, &[]).security_contexts()
        };
        let two = security_contexts_label(["host-admin", "a, b"]);
        assert_eq!(
            said(Some(&two)),
            Some(vec!["host-admin".to_string(), "a, b".to_string()])
        );
        assert_eq!(said(Some(&security_contexts_label([]))), Some(vec![]));
        assert_eq!(said(Some("host-admin")), None);
        assert_eq!(said(None), None);
    }

    #[test]
    fn satisfies_compound_and() {
        let caps = caps_with(
            "linux",
            "x86_64",
            &["docker"],
            &[("region", "us")],
            &["prod"],
        );
        let sel = EdgeSelector {
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            tools: vec!["docker".into()],
            labels: vec![LabelMatch::Equals("region".into(), "us".into())],
            tags: vec![TagMatch::Has("prod".into())],
        };
        assert!(caps.satisfies(&sel));
    }
}
