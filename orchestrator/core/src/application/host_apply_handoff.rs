// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An apply split by host (ADR-157 D6, Placement; Update of 2026-12-11).
//!
//! No node ever applies to its own host. An apply whose target includes
//! the serving node's own host is split: every other host is applied from
//! the serving node, and its own host is handed to one peer. The peer is
//! chosen deterministically, never by routing: the live member with the
//! lowest node id that is not on that host ([`executor_for`]). The peer's
//! node duty takes the hand-off and records the outcome; the serving node
//! waits for it.
//!
//! Every host of an apply is one row, keyed by (apply, host). A host is
//! applied at most once per apply. A row whose executor stopped mid-apply is
//! failed with that reason and never run again. A retry of the same apply
//! (the same idempotency key) re-runs only the hosts that did not apply. A
//! host's applied version is recorded only when its apply succeeded, so the
//! recorded versions are what actually landed.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::domain::shared_kernel::{NodeId, TenantId};

/// How often the serving node reads a handed-off host's row while it waits.
pub const WAIT_POLL: Duration = Duration::from_secs(1);
/// How often each node takes the hand-offs addressed to it.
pub const DRAIN_INTERVAL: Duration = Duration::from_secs(2);
/// How long an executor holds a host it is applying before the row is
/// failed as lost: past the longest apply.
pub const CLAIM_LEASE: Duration = Duration::from_secs(900);

/// A live cluster member and the edge daemon on its own host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberHost {
    pub node_id: NodeId,
    pub host_edge: NodeId,
}

/// Who applies `host` (the edge daemon on it): `me` unless `host` is my own
/// host, otherwise the live member with the lowest node id whose host is not
/// `host`. None when no such member is live.
pub fn executor_for(
    host: NodeId,
    me: NodeId,
    my_host: Option<NodeId>,
    members: &[MemberHost],
) -> Option<NodeId> {
    if my_host != Some(host) {
        return Some(me);
    }
    members
        .iter()
        .filter(|m| m.host_edge != host)
        .map(|m| m.node_id)
        .min_by_key(|n| n.0)
}

/// The apply id: one per call, or derived from the caller's idempotency
/// key so a retry of the same apply of the same version is the same apply.
pub fn apply_id(tenant: &TenantId, name: &str, version: i32, key: Option<&str>) -> Uuid {
    match key {
        Some(k) => Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!(
                "aegis:host-state-apply:{}:{name}:{version}:{k}",
                tenant.as_str()
            )
            .as_bytes(),
        ),
        None => Uuid::new_v4(),
    }
}

/// The id of the apply a person's approval `approval` runs. It names no
/// version, so the member that takes the apply up finds its rows by the
/// approval alone.
pub fn approved_apply_id(approval: Uuid) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("aegis:approved-host-state-apply:{approval}").as_bytes(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HostApplyStatus {
    /// Waiting for its executor.
    Pending,
    /// Its executor is applying it.
    Running,
    Applied,
    Failed,
}

impl HostApplyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Applied => "applied",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "applied" => Self::Applied,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    pub fn finished(self) -> bool {
        matches!(self, Self::Applied | Self::Failed)
    }
}

/// One host of one apply.
#[derive(Debug, Clone, PartialEq)]
pub struct HostApply {
    pub apply_id: Uuid,
    /// The host's id: an edge daemon, or a spoke.
    pub host: String,
    pub tenant_id: TenantId,
    pub state_name: String,
    pub version: i32,
    pub executor: NodeId,
    /// Who the apply is for; a handed-off host runs attested as them.
    pub principal: String,
    pub status: HostApplyStatus,
    /// The edge's report, its secrets already redacted.
    pub report: Option<Value>,
    pub error: Option<String>,
    pub attempts: i32,
    /// Every host an approved apply began with, in order, by its id in the
    /// run. Empty for any other apply.
    pub planned: Vec<String>,
}

impl HostApply {
    pub fn new(
        apply_id: Uuid,
        host: String,
        tenant_id: TenantId,
        state_name: String,
        version: i32,
        executor: NodeId,
        principal: String,
    ) -> Self {
        Self {
            apply_id,
            host,
            tenant_id,
            state_name,
            version,
            executor,
            principal,
            status: HostApplyStatus::Pending,
            report: None,
            error: None,
            attempts: 0,
            planned: Vec::new(),
        }
    }
}

/// The rows of applies split by host, and the members' hosts.
#[async_trait::async_trait]
pub trait HostApplyStore: Send + Sync {
    /// The live, active members that have recorded their host.
    async fn live_member_hosts(&self) -> anyhow::Result<Vec<MemberHost>>;
    /// Record the edge daemon on `node`'s own host.
    async fn record_member_host(&self, node: NodeId, host_edge: NodeId) -> anyhow::Result<()>;
    /// Open `row`: insert it if its (apply, host) has none; a failed row is
    /// reopened as pending for `row.executor` (a retry of the apply), and so
    /// is an applied row opened before `enrolled_at`, when the edge that
    /// reaches the host was enrolled; any other row is left as it is. A row
    /// opened again counts from now. The row as it now stands.
    async fn open(
        &self,
        row: &HostApply,
        enrolled_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<HostApply>;
    /// Open `row` of an approved apply: insert it if its (apply, host) has
    /// none, and leave any other as it is, a failed one too. The row as it
    /// now stands.
    async fn open_once(&self, row: &HostApply) -> anyhow::Result<HostApply>;
    /// Every row of an apply, in the order they were opened.
    async fn rows_of(&self, apply_id: Uuid) -> anyhow::Result<Vec<HostApply>>;
    /// Take the pending row (apply, host) addressed to `executor`, for the
    /// lease: false when it is not pending for it.
    async fn claim(
        &self,
        apply_id: Uuid,
        host: &str,
        executor: NodeId,
        until: DateTime<Utc>,
    ) -> anyhow::Result<bool>;
    /// The pending rows addressed to `executor`.
    async fn pending_for(&self, executor: NodeId) -> anyhow::Result<Vec<HostApply>>;
    /// Fail every running row whose lease lapsed before `now`: its executor
    /// stopped mid-apply, and the host is not applied again by this apply.
    async fn fail_lapsed(&self, now: DateTime<Utc>) -> anyhow::Result<u64>;
    /// Record a running row's outcome. When it applied, the host's applied
    /// version of the state is recorded in the same transaction.
    async fn finish(
        &self,
        apply_id: Uuid,
        host: &str,
        applied: bool,
        report: Option<Value>,
        error: Option<String>,
    ) -> anyhow::Result<()>;
    async fn get(&self, apply_id: Uuid, host: &str) -> anyhow::Result<Option<HostApply>>;
    /// The hosts an apply of exactly `version` of `name` was opened for, and
    /// when. An apply opens a host's row only after its approval. With them,
    /// every host an approved apply began with (`planned`), as of the apply's
    /// first row: one yes was for all of them, also for those the apply never
    /// came to. A host may be named more than once.
    async fn approvals(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> anyhow::Result<Vec<(String, DateTime<Utc>)>>;
    /// The version of `name` each host last applied.
    async fn applied_versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> anyhow::Result<Vec<(String, i32)>>;
}

/// The store in memory, for tests and single-node daemons.
#[derive(Default)]
pub struct InMemoryHostApplyStore {
    inner: parking_lot::Mutex<InMemory>,
}

#[derive(Default)]
struct InMemory {
    members: Vec<MemberHost>,
    rows: Vec<(HostApply, Option<DateTime<Utc>>)>,
    applied: Vec<(TenantId, String, String, i32)>,
    /// When each row was last opened.
    opened: HashMap<(Uuid, String), DateTime<Utc>>,
}

impl InMemoryHostApplyStore {
    /// Set the live members.
    pub fn set_members(&self, members: Vec<MemberHost>) {
        self.inner.lock().members = members;
    }
}

#[async_trait::async_trait]
impl HostApplyStore for InMemoryHostApplyStore {
    async fn live_member_hosts(&self) -> anyhow::Result<Vec<MemberHost>> {
        Ok(self.inner.lock().members.clone())
    }

    async fn record_member_host(&self, node: NodeId, host_edge: NodeId) -> anyhow::Result<()> {
        let mut s = self.inner.lock();
        s.members.retain(|m| m.node_id != node);
        s.members.push(MemberHost {
            node_id: node,
            host_edge,
        });
        Ok(())
    }

    async fn open(
        &self,
        row: &HostApply,
        enrolled_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<HostApply> {
        let mut inner = self.inner.lock();
        let s = &mut *inner;
        let key = (row.apply_id, row.host.clone());
        if let Some((have, claim)) = s
            .rows
            .iter_mut()
            .find(|(r, _)| r.apply_id == row.apply_id && r.host == row.host)
        {
            let opened = s.opened.get(&key).copied();
            let enrolled_since = opened.zip(enrolled_at).is_some_and(|(o, e)| o < e);
            if have.status == HostApplyStatus::Failed
                || (have.status == HostApplyStatus::Applied && enrolled_since)
            {
                have.status = HostApplyStatus::Pending;
                have.executor = row.executor;
                have.report = None;
                have.error = None;
                *claim = None;
                s.opened.insert(key, Utc::now());
            }
            return Ok(have.clone());
        }
        s.rows.push((row.clone(), None));
        s.opened.insert(key, Utc::now());
        Ok(row.clone())
    }

    async fn open_once(&self, row: &HostApply) -> anyhow::Result<HostApply> {
        let mut s = self.inner.lock();
        let have = s
            .rows
            .iter()
            .find(|(r, _)| r.apply_id == row.apply_id && r.host == row.host);
        if let Some((have, _)) = have {
            return Ok(have.clone());
        }
        s.rows.push((row.clone(), None));
        let key = (row.apply_id, row.host.clone());
        s.opened.insert(key, Utc::now());
        Ok(row.clone())
    }

    async fn rows_of(&self, apply_id: Uuid) -> anyhow::Result<Vec<HostApply>> {
        let s = self.inner.lock();
        let rows = s.rows.iter().map(|(r, _)| r);
        Ok(rows.filter(|r| r.apply_id == apply_id).cloned().collect())
    }

    async fn claim(
        &self,
        apply_id: Uuid,
        host: &str,
        executor: NodeId,
        until: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let mut s = self.inner.lock();
        let Some((row, claim)) = s.rows.iter_mut().find(|(r, _)| {
            r.apply_id == apply_id
                && r.host == host
                && r.executor == executor
                && r.status == HostApplyStatus::Pending
        }) else {
            return Ok(false);
        };
        row.status = HostApplyStatus::Running;
        row.attempts += 1;
        *claim = Some(until);
        Ok(true)
    }

    async fn pending_for(&self, executor: NodeId) -> anyhow::Result<Vec<HostApply>> {
        Ok(self
            .inner
            .lock()
            .rows
            .iter()
            .filter(|(r, _)| r.executor == executor && r.status == HostApplyStatus::Pending)
            .map(|(r, _)| r.clone())
            .collect())
    }

    async fn fail_lapsed(&self, now: DateTime<Utc>) -> anyhow::Result<u64> {
        let mut n = 0;
        for (row, claim) in self.inner.lock().rows.iter_mut() {
            if row.status == HostApplyStatus::Running && claim.is_some_and(|c| c < now) {
                row.status = HostApplyStatus::Failed;
                row.error = Some(LOST.into());
                n += 1;
            }
        }
        Ok(n)
    }

    async fn finish(
        &self,
        apply_id: Uuid,
        host: &str,
        applied: bool,
        report: Option<Value>,
        error: Option<String>,
    ) -> anyhow::Result<()> {
        let mut s = self.inner.lock();
        let Some((row, _)) = s.rows.iter_mut().find(|(r, _)| {
            r.apply_id == apply_id && r.host == host && r.status == HostApplyStatus::Running
        }) else {
            return Ok(());
        };
        row.status = if applied {
            HostApplyStatus::Applied
        } else {
            HostApplyStatus::Failed
        };
        row.report = report;
        row.error = error;
        let done = row.clone();
        if applied {
            s.applied.retain(|(t, n, h, _)| {
                !(t == &done.tenant_id && n == &done.state_name && h == host)
            });
            s.applied.push((
                done.tenant_id,
                done.state_name,
                host.to_string(),
                done.version,
            ));
        }
        Ok(())
    }

    async fn get(&self, apply_id: Uuid, host: &str) -> anyhow::Result<Option<HostApply>> {
        Ok(self
            .inner
            .lock()
            .rows
            .iter()
            .find(|(r, _)| r.apply_id == apply_id && r.host == host)
            .map(|(r, _)| r.clone()))
    }

    async fn applied_versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> anyhow::Result<Vec<(String, i32)>> {
        let mut v: Vec<(String, i32)> = self
            .inner
            .lock()
            .applied
            .iter()
            .filter(|(t, n, _, _)| t == tenant && n == name)
            .map(|(_, _, h, v)| (h.clone(), *v))
            .collect();
        v.sort();
        Ok(v)
    }

    async fn approvals(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> anyhow::Result<Vec<(String, DateTime<Utc>)>> {
        let s = self.inner.lock();
        let rows = s.rows.iter().map(|(r, _)| r);
        let of_version: Vec<&HostApply> = rows
            .filter(|r| &r.tenant_id == tenant && r.state_name == name && r.version == version)
            .collect();
        let opened = |r: &HostApply| s.opened.get(&(r.apply_id, r.host.clone())).copied();
        let mut approved = Vec::new();
        for &row in &of_version {
            approved.extend(opened(row).map(|at| (row.host.clone(), at)));
            let same = of_version.iter().filter(|r| r.apply_id == row.apply_id);
            if let Some(began) = same.filter_map(|r| opened(*r)).min() {
                approved.extend(row.planned.iter().map(|host| (host.clone(), began)));
            }
        }
        Ok(approved)
    }
}

/// The reason a host whose executor stopped mid-apply is failed.
pub const LOST: &str = "its executor stopped mid-apply: the host's state is unknown until it is \
     planned, and this apply does not run it again";

#[cfg(test)]
mod tests {
    use super::*;

    fn n(i: u128) -> NodeId {
        NodeId(Uuid::from_u128(i))
    }

    #[test]
    fn a_host_is_applied_by_this_node_unless_it_is_its_own_then_by_the_lowest_member_off_it() {
        let members = vec![
            MemberHost {
                node_id: n(9),
                host_edge: n(100),
            },
            MemberHost {
                node_id: n(7),
                host_edge: n(101),
            },
            MemberHost {
                node_id: n(5),
                host_edge: n(102),
            },
        ];
        // Another host: this node.
        assert_eq!(
            executor_for(n(101), n(9), Some(n(100)), &members),
            Some(n(9))
        );
        // Its own host: the lowest member off it, whatever the order.
        assert_eq!(
            executor_for(n(100), n(9), Some(n(100)), &members),
            Some(n(5))
        );
        assert_eq!(
            executor_for(n(102), n(5), Some(n(102)), &members),
            Some(n(7))
        );
        // Never a member on that host, even the lowest.
        let on_it = vec![
            MemberHost {
                node_id: n(1),
                host_edge: n(100),
            },
            MemberHost {
                node_id: n(9),
                host_edge: n(100),
            },
        ];
        assert_eq!(executor_for(n(100), n(9), Some(n(100)), &on_it), None);
        assert_eq!(executor_for(n(100), n(9), Some(n(100)), &[]), None);
    }

    #[tokio::test]
    async fn a_host_whose_executor_stopped_mid_apply_is_failed_and_never_run_again() {
        let store = InMemoryHostApplyStore::default();
        let t = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let id = Uuid::new_v4();
        let row = HostApply::new(id, "h".into(), t, "motd".into(), 1, n(5), "user-1".into());
        store.open(&row, None).await.unwrap();
        let past = Utc::now() - chrono::Duration::seconds(1);
        assert!(store.claim(id, "h", n(5), past).await.unwrap());
        // A second claim of the same host of the same apply is refused.
        assert!(!store.claim(id, "h", n(5), Utc::now()).await.unwrap());

        assert_eq!(store.fail_lapsed(Utc::now()).await.unwrap(), 1);
        let lost = store.get(id, "h").await.unwrap().unwrap();
        assert_eq!(lost.status, HostApplyStatus::Failed);
        assert_eq!(lost.error.as_deref(), Some(LOST));
        assert!(store.pending_for(n(5)).await.unwrap().is_empty());
        assert_eq!(lost.attempts, 1);
    }

    #[test]
    fn the_same_key_is_the_same_apply_and_none_is_always_a_new_one() {
        let t = TenantId::new("acme").unwrap();
        assert_eq!(
            apply_id(&t, "s", 2, Some("k")),
            apply_id(&t, "s", 2, Some("k"))
        );
        assert_ne!(
            apply_id(&t, "s", 2, Some("k")),
            apply_id(&t, "s", 3, Some("k"))
        );
        assert_ne!(apply_id(&t, "s", 2, None), apply_id(&t, "s", 2, None));
    }
}
