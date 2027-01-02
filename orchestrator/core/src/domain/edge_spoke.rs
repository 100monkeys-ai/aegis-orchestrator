// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Spokes: hosts a hub edge reaches over SSH (ADR-157 D10)
//!
//! A **hub** is an edge daemon whose configuration declares the `ssh-hub`
//! capability. A **spoke** is a host the hub reaches over SSH, as Ansible
//! reaches its hosts: an appliance, a host in another organisation's estate,
//! a host awaiting bootstrap, or a daemon host whose daemon is being
//! replaced.
//!
//! A spoke is an edge-model entry like an enrolled daemon: it has tags and
//! labels, selectors and groups match it, and a `HostState` target names it
//! as it names a daemon. It is recorded with the hub that reaches it, its
//! address, its SSH user, its **pinned host key**, and the tenant secret
//! (`path#field` under the tenant's `host-states/` store) that holds its SSH
//! private key. The key is read for a run and held by the hub only in memory
//! for the session; the host key is pinned at registration, and a hub
//! refuses a spoke whose presented key differs.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::edge::EdgeCapabilities;
use crate::domain::git_host_keys::SshHostKey;
use crate::domain::host_state::SecretRef;
use crate::domain::shared_kernel::{NodeId, TenantId};

/// The capability an edge daemon's configuration declares to be a hub. The
/// daemon advertises it among its `local_tools`, so a selector can name hubs
/// with `tools: [ssh-hub]`.
pub const SSH_HUB_CAPABILITY: &str = "ssh-hub";

/// The hub's tool that applies a host state on a spoke (the same resource
/// implementations as `host.apply`, shipped for the apply and removed after).
pub const SSH_HOST_APPLY: &str = "ssh.host.apply";

/// The hub's tool that reads a spoke's facts, as `host.facts` answers them.
pub const SSH_HOST_FACTS: &str = "ssh.host.facts";

/// The hub's tool that runs a command or a checkout on a spoke, as `cmd.run`
/// and `host.checkout` run on a host's own edge (ADR-157 clause 29).
pub const SSH_HOST_RUN: &str = "ssh.host.run";

/// A host reached over SSH through a hub edge of the same tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spoke {
    /// The spoke's id in the edge model; a `HostState` target names it as
    /// `{ Node: <id> }`.
    pub id: NodeId,
    pub tenant_id: TenantId,
    pub name: String,
    /// The hub edge that reaches it. Always an edge of `tenant_id`.
    pub hub: NodeId,
    /// Host name or IP address, as the hub dials it.
    pub address: String,
    pub port: u16,
    /// The SSH user. A user other than `root` runs the apply under
    /// `sudo -n`.
    pub user: String,
    /// The pinned host key. A presented key that differs is refused.
    pub host_key: SshHostKey,
    /// `path#field` of the SSH private key in the tenant's `host-states/`
    /// store. A name, never the key.
    pub ssh_key: String,
    pub tags: Vec<String>,
    pub labels: HashMap<String, String>,
    /// The enrolled edge daemon this host runs, when it runs one: set when
    /// its hub bootstraps it, or at registration for a daemon host whose
    /// daemon a different hub replaces. Never its hub (ADR-157 D10, D6). A
    /// daemon host may be a spoke of several hubs, one entry per (hub,
    /// daemon), so a hub ring can heal through them (Update R2, migration
    /// 072).
    #[serde(default)]
    pub daemon: Option<NodeId>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// The hub's tool that installs a release as a spoke's edge daemon,
/// enrolling it when it is not yet enrolled.
pub const SSH_EDGE_INSTALL: &str = "ssh.edge.install";

/// A release of the edge daemon: where its executable is, and its SHA-256,
/// which the hub and the spoke both check before it is installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonRelease {
    pub url: String,
    pub sha256: String,
}

impl DaemonRelease {
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.url.starts_with("https://") {
            out.push("release.url must be https".to_string());
        }
        if self.sha256.len() != 64 || !self.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            out.push("release.sha256 must be 64 hex digits".to_string());
        }
        out
    }
}

impl Spoke {
    /// The spoke as a selector reads it: its tags and labels. A spoke runs
    /// no daemon, so it advertises no tools.
    pub fn capabilities(&self) -> EdgeCapabilities {
        EdgeCapabilities {
            os: "linux".into(),
            tags: self.tags.clone(),
            custom_labels: self.labels.clone(),
            ..EdgeCapabilities::default()
        }
    }

    /// The SSH private key's reference, parsed.
    pub fn ssh_key_ref(&self) -> SecretRef {
        SecretRef::parse(&self.ssh_key).expect("validated at registration")
    }
}

/// What a person, a workflow or Zaru sends to register a spoke.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpokeRegistration {
    pub name: String,
    pub hub: String,
    pub address: String,
    #[serde(default)]
    pub port: Option<u16>,
    pub user: String,
    /// The host's public key line, `ssh-ed25519 AAAA…` (or a `known_hosts`
    /// line). Required: an unpinned spoke is refused.
    #[serde(default)]
    pub host_key: String,
    /// `path#field` of the SSH private key in the tenant's `host-states/`
    /// store, written there with `PUT /v1/host-state-secrets/{path}`.
    pub ssh_key: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// The enrolled daemon this host already runs, so a different hub can
    /// replace it.
    #[serde(default)]
    pub daemon: Option<String>,
}

impl SpokeRegistration {
    /// The spoke this registration describes, or every problem with it.
    pub fn validate(self, tenant: &TenantId, actor: &str) -> Result<Spoke, Vec<String>> {
        let mut problems = Vec::new();
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 128
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !name_ok {
            problems.push("name must be 1 to 128 letters, digits, '-', '_' or '.'".into());
        }
        let hub = match NodeId::from_string(&self.hub) {
            Ok(h) => Some(h),
            Err(_) => {
                problems.push(format!("hub {:?} is not an edge id", self.hub));
                None
            }
        };
        let address_ok = !self.address.is_empty()
            && self.address.len() <= 253
            && self
                .address
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'));
        if !address_ok {
            problems.push(
                "address must be a host name or an IP address (letters, digits, '-', '.', ':')"
                    .into(),
            );
        }
        let user_ok = !self.user.is_empty()
            && self.user.len() <= 32
            && !self.user.starts_with('-')
            && self
                .user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !user_ok {
            problems.push("user must be a POSIX user name".into());
        }
        let host_key = if self.host_key.trim().is_empty() {
            problems.push(
                "host_key is required: a spoke's host key is pinned when it is registered, \
                 and a hub refuses an unpinned host"
                    .into(),
            );
            None
        } else {
            match SshHostKey::parse(&self.host_key) {
                Ok(k) => Some(k),
                Err(e) => {
                    problems.push(format!("host_key: {e}"));
                    None
                }
            }
        };
        if SecretRef::parse(&self.ssh_key).is_none() {
            problems.push(
                "ssh_key must be `path#field` of the private key in the tenant's host-states \
                 store, never the key itself"
                    .into(),
            );
        }
        for tag in &self.tags {
            if tag.is_empty() || tag.len() > 64 {
                problems.push(format!("tag {tag:?} must be 1 to 64 characters"));
            }
        }
        let daemon = match self.daemon.as_deref().map(NodeId::from_string) {
            None => None,
            Some(Ok(d)) => Some(d),
            Some(Err(_)) => {
                problems.push(format!("daemon {:?} is not an edge id", self.daemon));
                None
            }
        };
        if daemon.is_some() && daemon == hub {
            problems.push(
                "a spoke's daemon cannot be its own hub: a daemon is never the executor of its \
                 own replacement"
                    .into(),
            );
        }
        match (hub, host_key) {
            (Some(hub), Some(host_key)) if problems.is_empty() => Ok(Spoke {
                id: NodeId::new(),
                tenant_id: tenant.clone(),
                name: self.name,
                hub,
                address: self.address,
                port: self.port.unwrap_or(22),
                user: self.user,
                host_key,
                ssh_key: self.ssh_key,
                tags: self.tags,
                labels: self.labels,
                daemon,
                created_by: actor.to_string(),
                created_at: Utc::now(),
            }),
            _ => Err(problems),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpokeRepoError {
    #[error("a spoke with that name already exists in this tenant")]
    Exists,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Where a tenant's spokes are kept. Every read is scoped to a tenant.
#[async_trait::async_trait]
pub trait SpokeRepository: Send + Sync {
    async fn create(&self, spoke: &Spoke) -> Result<(), SpokeRepoError>;
    async fn get(&self, tenant: &TenantId, id: &NodeId) -> Result<Option<Spoke>, SpokeRepoError>;
    async fn list_by_tenant(&self, tenant: &TenantId) -> Result<Vec<Spoke>, SpokeRepoError>;
    /// True when a spoke was removed.
    async fn delete(&self, tenant: &TenantId, id: &NodeId) -> Result<bool, SpokeRepoError>;
    /// Record the daemon a spoke runs, once its hub has enrolled it. A hub
    /// reaches a daemon through one entry: naming it on a second entry of
    /// the same hub is [`SpokeRepoError::Exists`].
    async fn set_daemon(
        &self,
        tenant: &TenantId,
        id: &NodeId,
        daemon: &NodeId,
    ) -> Result<(), SpokeRepoError>;
    /// The tenant's spoke entries that reach `daemon`, one per hub, by name.
    async fn list_by_daemon(
        &self,
        tenant: &TenantId,
        daemon: &NodeId,
    ) -> Result<Vec<Spoke>, SpokeRepoError>;
}

/// A tenant's spokes in memory, for tests.
#[derive(Default)]
pub struct InMemorySpokeRepository {
    spokes: parking_lot::Mutex<Vec<Spoke>>,
}

#[async_trait::async_trait]
impl SpokeRepository for InMemorySpokeRepository {
    async fn create(&self, spoke: &Spoke) -> Result<(), SpokeRepoError> {
        let mut spokes = self.spokes.lock();
        if spokes.iter().any(|s| {
            (s.tenant_id == spoke.tenant_id && s.name == spoke.name)
                || (spoke.daemon.is_some() && s.daemon == spoke.daemon && s.hub == spoke.hub)
        }) {
            return Err(SpokeRepoError::Exists);
        }
        spokes.push(spoke.clone());
        Ok(())
    }
    async fn get(&self, tenant: &TenantId, id: &NodeId) -> Result<Option<Spoke>, SpokeRepoError> {
        Ok(self
            .spokes
            .lock()
            .iter()
            .find(|s| &s.tenant_id == tenant && &s.id == id)
            .cloned())
    }
    async fn list_by_tenant(&self, tenant: &TenantId) -> Result<Vec<Spoke>, SpokeRepoError> {
        Ok(self
            .spokes
            .lock()
            .iter()
            .filter(|s| &s.tenant_id == tenant)
            .cloned()
            .collect())
    }
    async fn delete(&self, tenant: &TenantId, id: &NodeId) -> Result<bool, SpokeRepoError> {
        let mut spokes = self.spokes.lock();
        let before = spokes.len();
        spokes.retain(|s| !(&s.tenant_id == tenant && &s.id == id));
        Ok(spokes.len() != before)
    }
    async fn set_daemon(
        &self,
        tenant: &TenantId,
        id: &NodeId,
        daemon: &NodeId,
    ) -> Result<(), SpokeRepoError> {
        let mut spokes = self.spokes.lock();
        let hub = spokes.iter().find(|s| &s.id == id).map(|s| s.hub);
        if spokes
            .iter()
            .any(|s| s.daemon.as_ref() == Some(daemon) && &s.id != id && Some(s.hub) == hub)
        {
            return Err(SpokeRepoError::Exists);
        }
        for s in spokes.iter_mut() {
            if &s.tenant_id == tenant && &s.id == id {
                s.daemon = Some(*daemon);
            }
        }
        Ok(())
    }
    async fn list_by_daemon(
        &self,
        tenant: &TenantId,
        daemon: &NodeId,
    ) -> Result<Vec<Spoke>, SpokeRepoError> {
        let mut out: Vec<Spoke> = self
            .spokes
            .lock()
            .iter()
            .filter(|s| &s.tenant_id == tenant && s.daemon.as_ref() == Some(daemon))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO";

    fn registration() -> SpokeRegistration {
        SpokeRegistration {
            name: "appliance-1".into(),
            hub: NodeId::new().to_string(),
            address: "10.201.0.9".into(),
            port: None,
            user: "aegis".into(),
            host_key: HOST_KEY.into(),
            ssh_key: "ssh/appliance-1#private_key".into(),
            tags: vec!["appliance".into()],
            labels: HashMap::new(),
            daemon: None,
        }
    }

    fn tenant() -> TenantId {
        TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap()
    }

    #[test]
    fn a_spoke_is_registered_with_its_hub_address_user_and_pinned_host_key() {
        let spoke = registration().validate(&tenant(), "user-1").unwrap();
        assert_eq!(spoke.port, 22);
        assert_eq!(spoke.host_key.to_line(), HOST_KEY);
        assert_eq!(spoke.ssh_key_ref().path, "ssh/appliance-1");
        assert_eq!(spoke.capabilities().tags, vec!["appliance".to_string()]);
    }

    #[test]
    fn an_unpinned_spoke_is_refused() {
        let problems = SpokeRegistration {
            host_key: String::new(),
            ..registration()
        }
        .validate(&tenant(), "user-1")
        .unwrap_err();
        assert!(
            problems.iter().any(|p| p.contains("host_key is required")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_private_key_in_place_of_its_path_is_refused() {
        let problems = SpokeRegistration {
            ssh_key: "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
            ..registration()
        }
        .validate(&tenant(), "user-1")
        .unwrap_err();
        assert!(
            problems.iter().any(|p| p.contains("ssh_key")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_spoke_whose_daemon_is_its_hub_is_refused() {
        let r = registration();
        let problems = SpokeRegistration {
            daemon: Some(r.hub.clone()),
            ..r
        }
        .validate(&tenant(), "user-1")
        .unwrap_err();
        assert!(
            problems.iter().any(|p| p.contains("own replacement")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_user_or_address_that_could_carry_an_option_is_refused() {
        let problems = SpokeRegistration {
            user: "-oProxyCommand=x".into(),
            address: "host;rm".into(),
            ..registration()
        }
        .validate(&tenant(), "user-1")
        .unwrap_err();
        assert_eq!(problems.len(), 2, "{problems:?}");
    }
}
