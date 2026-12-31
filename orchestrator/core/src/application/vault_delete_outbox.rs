// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Vault deletes owed by records that are gone, done until the vault
//! confirms (ADR-164, Update of 2026-12-10).
//!
//! Deleting an owning record (a credential binding, a webhook source, a
//! team, a tenant) writes a pending delete in the same PostgreSQL
//! transaction (migration 077). [`VaultDeleteDrain`] runs on every node: it
//! claims due rows (a claim is exclusive and leased, so two nodes never take
//! the same row and a node that dies mid-way loses its claim when the lease
//! runs out), renews its claim on each row directly before that row's delete,
//! since a path can be in use again once another node has done it, deletes it
//! in the vault, where an entry already gone is done, and removes the row only
//! then. A failure keeps the row and retries it after a backoff that doubles
//! up to [`MAX_BACKOFF`].
//!
//! The vault can make a write after its caller gave up waiting, and so after
//! the delete too. Where one may still come, the row says until when
//! (migration 182), and it is removed only by a look at the path after that
//! time which finds nothing.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::secrets::{SecretStore, SecretsError};

/// How often each node drains.
pub const DRAIN_INTERVAL: Duration = Duration::from_secs(30);
/// How long a claim holds before another node may take the row.
pub const CLAIM_LEASE: Duration = Duration::from_secs(300);
/// The most rows one drain claims.
pub const CLAIM_LIMIT: i64 = 50;
/// The first retry waits this long, then twice as long each time.
pub const FIRST_BACKOFF: Duration = Duration::from_secs(30);
/// The longest wait between retries.
pub const MAX_BACKOFF: Duration = Duration::from_secs(6 * 3600);
/// How long after a delete is owed a write to its path may still be made. A
/// caller waits half a minute for one, and the vault ends a request by itself
/// after 90 seconds unless it is configured otherwise; this is far more.
pub const LATE_WRITE: Duration = Duration::from_secs(600);

/// A vault delete owed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingVaultDelete {
    pub id: Uuid,
    pub mount: String,
    pub path: String,
    /// Every entry under `path`, else the entry at `path`.
    pub prefix: bool,
    /// Attempts made before this one.
    pub attempts: i32,
    /// Until when a write to `path`, or under it, may still be made; none where
    /// none can.
    pub late_until: Option<DateTime<Utc>>,
}

/// The pending deletes, as stored.
#[async_trait]
pub trait VaultDeleteQueue: Send + Sync {
    /// Claim up to `limit` due rows for `node` for `lease`: rows no other
    /// live claim holds. Two concurrent claims never return the same row.
    async fn claim(
        &self,
        node: &str,
        limit: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Vec<PendingVaultDelete>>;
    /// Hold `node`'s claim on `id` for `lease` from `now` on. `false` when
    /// the claim is lost: another node took the row, or it is done.
    async fn renew(
        &self,
        id: Uuid,
        node: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool>;
    /// The vault confirmed: the row is removed, unless a write to its path may
    /// still be made after `now`. Whether it was removed.
    async fn complete(&self, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<bool>;
    /// Not done: kept, released, and due again at `next`.
    async fn retry_later(&self, id: Uuid, error: &str, next: DateTime<Utc>) -> anyhow::Result<()>;
}

/// The wait before the retry after `attempts` failed attempts.
pub fn backoff(attempts: i32) -> Duration {
    let doublings = attempts.clamp(0, 20) as u32;
    FIRST_BACKOFF
        .checked_mul(1u32 << doublings)
        .map_or(MAX_BACKOFF, |d| d.min(MAX_BACKOFF))
}

/// The whole tree a tenant owns in the vault, as (mount, prefix): a
/// person's `users/<tenant>/` and a team's `teams/<tenant>/` in the realm's
/// mount, an organisation's own mount. `None` for the platform and for the
/// realm's own tenant, whose trees hold every person's and team's and are
/// never deleted whole.
pub fn owned_tree(tenant: &crate::domain::shared_kernel::TenantId) -> Option<(String, String)> {
    use crate::domain::secrets::SecretPath;
    let t = tenant.as_str();
    if tenant.is_system() || t == "zaru-consumer" {
        return None;
    }
    let at = if t.starts_with("u-") {
        SecretPath::for_tenant(tenant.clone(), "kv", format!("users/{t}/"))
    } else {
        // A team's path gains its teams/<tenant>/ prefix; an organisation's
        // own mount is its whole tree.
        SecretPath::for_tenant(tenant.clone(), "kv", "")
    };
    Some((at.effective_mount(), at.path().to_string()))
}

/// What one drain did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DrainReport {
    pub claimed: usize,
    pub completed: usize,
    pub retried: usize,
    /// Deleted, and kept to look at the path again.
    pub waiting: usize,
}

pub struct VaultDeleteDrain {
    store: Arc<dyn SecretStore>,
    queue: Arc<dyn VaultDeleteQueue>,
    node: String,
}

impl VaultDeleteDrain {
    pub fn new(
        store: Arc<dyn SecretStore>,
        queue: Arc<dyn VaultDeleteQueue>,
        node: impl Into<String>,
    ) -> Self {
        Self {
            store,
            queue,
            node: node.into(),
        }
    }

    /// Claim the due rows and do each.
    pub async fn drain_once(&self, now: DateTime<Utc>) -> anyhow::Result<DrainReport> {
        let claimed = self
            .queue
            .claim(&self.node, CLAIM_LIMIT, CLAIM_LEASE, now)
            .await?;
        let mut report = DrainReport {
            claimed: claimed.len(),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        for pending in claimed {
            let at = now
                + chrono::Duration::from_std(started.elapsed())
                    .unwrap_or_else(|_| chrono::Duration::zero());
            if !self
                .queue
                .renew(pending.id, &self.node, CLAIM_LEASE, at)
                .await?
            {
                tracing::info!(
                    id = %pending.id,
                    "a claim on a vault delete was lost before the delete; it is left to the node that has it"
                );
                continue;
            }
            match self.delete(&pending).await {
                Ok(found) => {
                    // What was found may not be the last that comes.
                    let look_again = found && pending.late_until.is_some();
                    if !look_again && self.queue.complete(pending.id, now).await? {
                        report.completed += 1;
                        continue;
                    }
                    let why = "deleted; a write that was under way may still come";
                    self.queue
                        .retry_later(pending.id, why, next_look(&pending, now))
                        .await?;
                    report.waiting += 1;
                }
                Err(e) => {
                    let next = now
                        + chrono::Duration::from_std(backoff(pending.attempts))
                            .unwrap_or_else(|_| chrono::Duration::hours(6));
                    self.queue
                        .retry_later(pending.id, &e.to_string(), next)
                        .await?;
                    report.retried += 1;
                }
            }
        }
        Ok(report)
    }

    /// Do it. Whether something was there; at a single path that is asked only
    /// where a write may come late.
    async fn delete(&self, pending: &PendingVaultDelete) -> Result<bool, SecretsError> {
        let (mount, path) = (&pending.mount, &pending.path);
        if !pending.prefix {
            let empty = pending.late_until.is_some()
                && matches!(
                    self.store.read(mount, path).await,
                    Err(SecretsError::SecretNotFound { .. })
                );
            gone_is_done(self.store.delete(mount, path).await)?;
            return Ok(!empty);
        }
        let mut folders = vec![prefix_folder(&pending.path)];
        let mut leaves = Vec::new();
        while let Some(folder) = folders.pop() {
            let listed = match self.store.list(&pending.mount, &folder).await {
                Ok(listed) => listed,
                Err(SecretsError::SecretNotFound { .. }) => Vec::new(),
                Err(e) => return Err(e),
            };
            for entry in listed {
                if entry.ends_with('/') {
                    folders.push(entry);
                } else {
                    leaves.push(entry);
                }
            }
        }
        for leaf in &leaves {
            gone_is_done(self.store.delete(&pending.mount, leaf).await)?;
        }
        Ok(!leaves.is_empty())
    }
}

/// When the path of `pending`, deleted at `now`, is looked at again: after its
/// backoff, and once as soon as no write can come any more.
fn next_look(pending: &PendingVaultDelete, now: DateTime<Utc>) -> DateTime<Utc> {
    let after = |wait: Duration| {
        now + chrono::Duration::from_std(wait).unwrap_or_else(|_| chrono::Duration::hours(6))
    };
    match pending.late_until {
        Some(until) if until > now => after(backoff(pending.attempts)).min(until),
        _ => after(FIRST_BACKOFF),
    }
}

fn prefix_folder(path: &str) -> String {
    if path.is_empty() || path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    }
}

fn gone_is_done(result: Result<(), SecretsError>) -> Result<(), SecretsError> {
    match result {
        Ok(()) | Err(SecretsError::SecretNotFound { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "vault_delete_outbox_tests.rs"]
mod tests;
