// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Vault entries left behind by deletes that deleted nothing.
//!
//! Until aegis-orchestrator 63337681, `OpenBaoSecretStore::delete` was a
//! no-op that answered success, so every secret whose owner was removed
//! stayed in the vault (ADR-164, Update of 2026-12-10, S5). This module
//! finds those entries and, when asked, deletes them: idempotently, and an
//! entry only when its owning record provably does not exist.
//!
//! Each kind's ownership rule is explicit here ([`EntryKind`],
//! [`VaultOwners`]):
//!
//! - a credential binding's secret
//!   (`…/<user>/credentials/<binding id>`) is owned by the
//!   `credential_bindings` row of that id;
//! - a workflow run's execution token (`…/<user>/executions/<run id>`) is
//!   owned by the `workflow_executions` row of that id. A finished run's
//!   token is kept and reported, never deleted here;
//! - a webhook source's secret (`…/webhooks/<name>/<secret id>`, or
//!   `…/webhooks/<name>` of a source stored before migration 183) is owned
//!   by the `webhook_sources` row of its tenant, name and secret id.
//!
//! Everything else is kept and only counted:
//!
//! - host-state secrets, workspace secrets and staged writes waiting for
//!   their person, whose vault entry is itself the record;
//! - a declared client's secrets;
//! - any entry whose kind or owner cannot be determined, including when an
//!   owner lookup fails.
//!
//! The platform's own mount (`aegis-system`) is never listed. An
//! organisation's mount that cannot be listed is reported as one
//! undetermined `mount` row, and the walk goes on. Nothing here
//! reads, logs or answers a value or a name: the report counts per kind,
//! tenant and outcome.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use uuid::Uuid;

use crate::domain::secrets::{SecretStore, SecretsError};

/// How often the `vault-orphan-report` duty counts the entries whose owner
/// is gone.
pub const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// The realm mount every person's and team's secrets live in.
pub const REALM_MOUNT: &str = "tenant-zaru-consumer/kv";
/// The realm mount's trees the platform's policy admits: people's, teams'
/// and declared clients'.
pub const REALM_TREES: [&str; 3] = ["users/", "teams/", "clients/"];

/// The tenants whose own mounts are never walked: the realm's own (walked
/// as the realm mount) and the platform's.
const NOT_WALKED: [&str; 2] = ["zaru-consumer", "aegis-system"];

/// What a vault entry is, by its path within its tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    CredentialBinding(Uuid),
    ExecutionToken(Uuid),
    WebhookSource(String, Option<Uuid>),
    HostStateSecret,
    WorkspaceSecret,
    StagedWrite,
    ClientSecret,
    Unknown,
}

impl EntryKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::CredentialBinding(_) => "credential_binding",
            Self::ExecutionToken(_) => "execution_token",
            Self::WebhookSource(..) => "webhook_source",
            Self::HostStateSecret => "host_state_secret",
            Self::WorkspaceSecret => "workspace_secret",
            Self::StagedWrite => "staged_write",
            Self::ClientSecret => "client_secret",
            Self::Unknown => "unknown",
        }
    }
}

/// The kind of the entry at `rel`, its path below its tenant's own root:
/// for a person's tenant (`u-…`) the path after `users/<tenant>/`; for a
/// team's (`t-…`) the path after `teams/<tenant>/`; for an organisation's,
/// the path in its own mount.
pub fn classify(tenant: &str, rel: &str) -> EntryKind {
    let segments: Vec<&str> = rel.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return EntryKind::Unknown;
    }
    match segments.as_slice() {
        ["host-states", ..] => EntryKind::HostStateSecret,
        ["secrets", ..] => EntryKind::WorkspaceSecret,
        ["pending-secret-writes", _] => EntryKind::StagedWrite,
        ["webhooks", name] => EntryKind::WebhookSource(name.to_string(), None),
        ["webhooks", name, id] => Uuid::parse_str(id)
            .map(|id| EntryKind::WebhookSource(name.to_string(), Some(id)))
            .unwrap_or(EntryKind::Unknown),
        _ => {
            // A person's tenant keeps its people's paths directly under its
            // root; any other tenant keeps them under users/<tenant>/.
            let own = if tenant.starts_with("u-") {
                segments.as_slice()
            } else {
                match segments.as_slice() {
                    ["users", t, rest @ ..] if *t == tenant => rest,
                    _ => return EntryKind::Unknown,
                }
            };
            match own {
                [_user, "credentials", id] => Uuid::parse_str(id)
                    .map(EntryKind::CredentialBinding)
                    .unwrap_or(EntryKind::Unknown),
                [_user, "executions", id] => Uuid::parse_str(id)
                    .map(EntryKind::ExecutionToken)
                    .unwrap_or(EntryKind::Unknown),
                _ => EntryKind::Unknown,
            }
        }
    }
}

/// Whether a run is there, and finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Missing,
    Unfinished,
    Finished,
}

/// The records that own vault entries. An error is an owner that could not
/// be determined: its entry is kept.
#[async_trait]
pub trait VaultOwners: Send + Sync {
    /// The organisation tenants, each with its own mount `tenant-<slug>/kv`.
    async fn organisation_tenants(&self) -> anyhow::Result<Vec<String>>;
    async fn credential_binding_exists(&self, id: Uuid) -> anyhow::Result<bool>;
    async fn run_state(&self, id: Uuid) -> anyhow::Result<RunState>;
    /// Whether the source `name` is there and keeps its secret at the place
    /// `secret_id`.
    async fn webhook_source_exists(
        &self,
        tenant: &str,
        name: &str,
        secret_id: Option<Uuid>,
    ) -> anyhow::Result<bool>;
}

/// What happened to an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Its owner is gone: deleted, or (dry run) would be.
    Orphaned,
    /// Its owner is there.
    Owned,
    /// A finished run's execution token: kept, reported.
    RunFinished,
    /// Its own record (host-state, workspace, staged, client): kept.
    NotReconciled,
    /// Kind or owner undetermined: kept.
    Undetermined,
    /// Orphaned, but the delete failed: kept, retried by a later run.
    DeleteFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ReportKey {
    pub kind: &'static str,
    pub tenant: String,
    pub outcome: Outcome,
}

/// Counts per kind, tenant and outcome: no value, no name, no path.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub applied: bool,
    pub rows: Vec<ReportRow>,
    pub orphaned: usize,
    pub deleted: usize,
}

#[derive(Debug, Serialize)]
pub struct ReportRow {
    pub kind: &'static str,
    pub tenant: String,
    pub outcome: Outcome,
    pub count: usize,
}

/// Every leaf path under `folder` in `mount`.
async fn leaves(
    store: &dyn SecretStore,
    mount: &str,
    folder: &str,
) -> Result<Vec<String>, SecretsError> {
    let mut out = Vec::new();
    let mut pending = vec![folder.to_string()];
    while let Some(folder) = pending.pop() {
        for path in store.list(mount, &folder).await? {
            if path.ends_with('/') {
                pending.push(path);
            } else {
                out.push(path);
            }
        }
    }
    Ok(out)
}

pub struct VaultOrphans {
    store: Arc<dyn SecretStore>,
    owners: Arc<dyn VaultOwners>,
}

impl VaultOrphans {
    pub fn new(store: Arc<dyn SecretStore>, owners: Arc<dyn VaultOwners>) -> Self {
        Self { store, owners }
    }

    /// Walk every tenant's mount, classify each entry, and, when `apply`,
    /// delete those whose owner is gone. A walk that fails is an error and
    /// deletes nothing further.
    pub async fn run(&self, apply: bool) -> anyhow::Result<Report> {
        let mut counts: BTreeMap<ReportKey, usize> = BTreeMap::new();
        let mut report = Report {
            applied: apply,
            ..Default::default()
        };

        // (mount, full path, tenant, path within the tenant's root)
        let mut entries: Vec<(String, String, String, Option<String>)> = Vec::new();
        // The realm mount is read by the trees the policy admits, never its
        // root, which the deployed policy refuses to list.
        let mut realm = Vec::new();
        for tree in REALM_TREES {
            realm.extend(leaves(self.store.as_ref(), REALM_MOUNT, tree).await?);
        }
        for path in realm {
            let (tenant, rel) = match path.split_once('/') {
                Some(("users", rest)) | Some(("teams", rest)) => match rest.split_once('/') {
                    Some((t, rel))
                        if (path.starts_with("users/") && t.starts_with("u-"))
                            || (path.starts_with("teams/") && t.starts_with("t-")) =>
                    {
                        (t.to_string(), Some(rel.to_string()))
                    }
                    // The realm's own tenant keeps its people's paths at
                    // users/zaru-consumer/…, read as any tenant's own mount.
                    Some(("zaru-consumer", _)) if path.starts_with("users/") => {
                        ("zaru-consumer".to_string(), Some(path.clone()))
                    }
                    _ => ("zaru-consumer".to_string(), None),
                },
                Some(("clients", _)) => ("zaru-consumer".to_string(), Some(String::new())),
                _ => ("zaru-consumer".to_string(), None),
            };
            entries.push((REALM_MOUNT.to_string(), path, tenant, rel));
        }
        for slug in self.owners.organisation_tenants().await? {
            if NOT_WALKED.contains(&slug.as_str()) {
                continue;
            }
            let mount = format!("tenant-{slug}/kv");
            // A mount the platform may not list (the policy admits only the
            // realm's and its own) is reported, and the walk goes on.
            match leaves(self.store.as_ref(), &mount, "").await {
                Ok(paths) => {
                    for path in paths {
                        entries.push((mount.clone(), path.clone(), slug.clone(), Some(path)));
                    }
                }
                Err(_) => {
                    *counts
                        .entry(ReportKey {
                            kind: "mount",
                            tenant: slug.clone(),
                            outcome: Outcome::Undetermined,
                        })
                        .or_default() += 1;
                }
            }
        }

        for (mount, path, tenant, rel) in entries {
            let kind = match rel.as_deref() {
                Some("") if path.starts_with("clients/") => EntryKind::ClientSecret,
                Some(rel) => classify(&tenant, rel),
                None => EntryKind::Unknown,
            };
            let mut outcome = self.outcome_of(&tenant, &kind).await;
            if outcome == Outcome::Orphaned {
                report.orphaned += 1;
                if apply {
                    match self.store.delete(&mount, &path).await {
                        Ok(()) => report.deleted += 1,
                        Err(_) => outcome = Outcome::DeleteFailed,
                    }
                }
            }
            *counts
                .entry(ReportKey {
                    kind: kind.label(),
                    tenant,
                    outcome,
                })
                .or_default() += 1;
        }
        report.rows = counts
            .into_iter()
            .map(|(k, count)| ReportRow {
                kind: k.kind,
                tenant: k.tenant,
                outcome: k.outcome,
                count,
            })
            .collect();
        Ok(report)
    }

    /// The periodic check (the `vault-orphan-report` duty): a dry run that
    /// only counts. It deletes nothing. Above zero it logs at error level and
    /// sets `aegis_vault_orphaned_entries`, so an alert can fire; the count
    /// is the gauge's value either way.
    pub async fn check(&self) -> anyhow::Result<usize> {
        let report = self.run(false).await?;
        metrics::gauge!("aegis_vault_orphaned_entries").set(report.orphaned as f64);
        if report.orphaned > 0 {
            let by_kind: BTreeMap<&str, usize> = report
                .rows
                .iter()
                .filter(|r| r.outcome == Outcome::Orphaned)
                .fold(BTreeMap::new(), |mut m, r| {
                    *m.entry(r.kind).or_default() += r.count;
                    m
                });
            tracing::error!(
                orphaned = report.orphaned,
                ?by_kind,
                "vault entries whose owning record is gone: a delete did not reach the vault; \
                 `aegis daemon vault-orphans` reports them and --apply deletes them"
            );
        }
        Ok(report.orphaned)
    }

    async fn outcome_of(&self, tenant: &str, kind: &EntryKind) -> Outcome {
        let owned = |found: anyhow::Result<bool>| match found {
            Ok(true) => Outcome::Owned,
            Ok(false) => Outcome::Orphaned,
            Err(_) => Outcome::Undetermined,
        };
        match kind {
            EntryKind::CredentialBinding(id) => {
                owned(self.owners.credential_binding_exists(*id).await)
            }
            EntryKind::ExecutionToken(id) => match self.owners.run_state(*id).await {
                Ok(RunState::Missing) => Outcome::Orphaned,
                Ok(RunState::Unfinished) => Outcome::Owned,
                Ok(RunState::Finished) => Outcome::RunFinished,
                Err(_) => Outcome::Undetermined,
            },
            EntryKind::WebhookSource(name, secret_id) => owned(
                self.owners
                    .webhook_source_exists(tenant, name, *secret_id)
                    .await,
            ),
            EntryKind::HostStateSecret
            | EntryKind::WorkspaceSecret
            | EntryKind::StagedWrite
            | EntryKind::ClientSecret => Outcome::NotReconciled,
            EntryKind::Unknown => Outcome::Undetermined,
        }
    }
}

#[cfg(test)]
#[path = "vault_orphans_tests.rs"]
mod tests;
