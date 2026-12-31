// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A delete owed survives a crash between the database commit and the vault
//! delete, waits out a vault outage with backoff, and is done exactly once
//! when two nodes drain at the same time.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use super::*;
use crate::domain::secrets::{DomainDynamicSecret, SensitiveString};
use crate::infrastructure::secrets_manager::TestSecretStore;

const REALM: &str = "tenant-zaru-consumer/kv";

/// The queue as migration 077 keeps it: a claim takes only due rows no live
/// claim holds, under one lock, as FOR UPDATE SKIP LOCKED does.
#[derive(Default)]
struct Queue {
    rows: Mutex<Vec<Row>>,
}

#[derive(Clone)]
struct Row {
    pending: PendingVaultDelete,
    next_attempt_at: DateTime<Utc>,
    claimed_by: Option<String>,
    claimed_until: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

impl Queue {
    /// What the owning record's transaction writes.
    fn enqueue(&self, mount: &str, path: &str, prefix: bool, now: DateTime<Utc>) {
        self.rows.lock().unwrap().push(Row {
            pending: PendingVaultDelete {
                id: Uuid::new_v4(),
                mount: mount.into(),
                path: path.into(),
                prefix,
                attempts: 0,
                late_until: None,
            },
            next_attempt_at: now,
            claimed_by: None,
            claimed_until: None,
            last_error: None,
        });
    }
    /// A write may still come at each path that is owed, until `until`.
    fn late(&self, until: DateTime<Utc>) {
        for row in self.rows.lock().unwrap().iter_mut() {
            row.pending.late_until = Some(until);
        }
    }
    fn len(&self) -> usize {
        self.rows.lock().unwrap().len()
    }
}

#[async_trait]
impl VaultDeleteQueue for Queue {
    async fn claim(
        &self,
        node: &str,
        limit: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Vec<PendingVaultDelete>> {
        let mut rows = self.rows.lock().unwrap();
        let mut out = Vec::new();
        for row in rows.iter_mut() {
            if out.len() as i64 >= limit {
                break;
            }
            if row.next_attempt_at <= now && row.claimed_until.is_none_or(|until| until < now) {
                row.claimed_by = Some(node.to_string());
                row.claimed_until = Some(now + chrono::Duration::from_std(lease).unwrap());
                out.push(row.pending.clone());
                row.pending.attempts += 1;
            }
        }
        Ok(out)
    }
    async fn renew(
        &self,
        id: Uuid,
        node: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows
            .iter_mut()
            .find(|row| row.pending.id == id && row.claimed_by.as_deref() == Some(node))
        else {
            return Ok(false);
        };
        row.claimed_until = Some(now + chrono::Duration::from_std(lease).unwrap());
        Ok(true)
    }
    async fn complete(&self, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<bool> {
        let mut rows = self.rows.lock().unwrap();
        let before = rows.len();
        rows.retain(|r| {
            r.pending.id != id || r.pending.late_until.is_some_and(|until| until > now)
        });
        Ok(rows.len() < before)
    }
    async fn retry_later(&self, id: Uuid, error: &str, next: DateTime<Utc>) -> anyhow::Result<()> {
        for row in self.rows.lock().unwrap().iter_mut() {
            if row.pending.id == id {
                row.claimed_by = None;
                row.claimed_until = None;
                row.next_attempt_at = next;
                row.last_error = Some(error.to_string());
            }
        }
        Ok(())
    }
}

/// The test store, whose deletes can fail as in a vault outage, and which
/// records every delete it does.
#[derive(Default)]
struct Vault {
    inner: TestSecretStore,
    down: AtomicBool,
    deleted: Mutex<Vec<String>>,
    /// What happens elsewhere while the next delete is under way.
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait]
impl SecretStore for Vault {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.inner.read(engine, path).await
    }
    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        self.inner.write(engine, path, secret).await
    }
    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        self.inner.generate_dynamic(engine, role).await
    }
    async fn renew_lease(
        &self,
        lease_id: &str,
        increment: Duration,
    ) -> Result<Duration, SecretsError> {
        self.inner.renew_lease(lease_id, increment).await
    }
    async fn revoke_lease(&self, lease_id: &str) -> Result<(), SecretsError> {
        self.inner.revoke_lease(lease_id).await
    }
    async fn transit_sign(&self, key_name: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.inner.transit_sign(key_name, data).await
    }
    async fn transit_verify(
        &self,
        key_name: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        self.inner.transit_verify(key_name, data, signature).await
    }
    async fn transit_encrypt(
        &self,
        key_name: &str,
        plaintext: &[u8],
    ) -> Result<String, SecretsError> {
        self.inner.transit_encrypt(key_name, plaintext).await
    }
    async fn transit_decrypt(
        &self,
        key_name: &str,
        ciphertext: &str,
    ) -> Result<Vec<u8>, SecretsError> {
        self.inner.transit_decrypt(key_name, ciphertext).await
    }
    async fn delete(&self, engine: &str, path: &str) -> Result<(), SecretsError> {
        let during = self.during.lock().unwrap().take();
        if let Some(act) = during {
            act();
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(SecretsError::ConfigError("503 the vault is sealed".into()));
        }
        self.deleted
            .lock()
            .unwrap()
            .push(format!("{engine}/{path}"));
        self.inner.delete(engine, path).await
    }
    async fn list(&self, engine: &str, prefix: &str) -> Result<Vec<String>, SecretsError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(SecretsError::ConfigError("503 the vault is sealed".into()));
        }
        self.inner.list(engine, prefix).await
    }
}

async fn put(vault: &Vault, path: &str) {
    vault
        .inner
        .write(
            REALM,
            path,
            HashMap::from([("f".to_string(), SensitiveString::new("v"))]),
        )
        .await
        .unwrap();
}

async fn present(vault: &Vault, path: &str) -> bool {
    vault.inner.read(REALM, path).await.is_ok()
}

/// The owning record's transaction committed and the node died before the
/// vault delete: the row is all that is left, and any node's drain does the
/// delete and removes it. Draining again does nothing.
#[tokio::test]
async fn a_delete_owed_when_the_node_died_after_the_commit_is_done_by_the_drain() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let path = format!("users/u-1/sub-1/credentials/{}", Uuid::new_v4());
    put(&vault, &path).await;
    let now = Utc::now();
    queue.enqueue(REALM, &path, false, now);

    let drain = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-b");
    let report = drain.drain_once(now).await.unwrap();

    assert_eq!((report.claimed, report.completed), (1, 1));
    assert!(!present(&vault, &path).await);
    assert_eq!(queue.len(), 0);
    assert_eq!(drain.drain_once(now).await.unwrap(), DrainReport::default());
}

/// An entry already gone (a second delete, or a delete that reached the
/// vault before the crash) is done, not an error.
#[tokio::test]
async fn an_entry_already_gone_is_done() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let now = Utc::now();
    queue.enqueue(REALM, "users/u-1/webhooks/never-written", false, now);

    let report = VaultDeleteDrain::new(vault, queue.clone(), "node-a")
        .drain_once(now)
        .await
        .unwrap();

    assert_eq!(report.completed, 1);
    assert_eq!(queue.len(), 0);
}

/// While the vault is down the row is kept, released and not retried
/// before its backoff; once the vault is back and the row is due, it is
/// done.
#[tokio::test]
async fn a_vault_outage_keeps_the_row_and_retries_it_after_its_backoff() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let path = "teams/t-1/webhooks/gh";
    put(&vault, path).await;
    let t0 = Utc::now();
    queue.enqueue(REALM, path, false, t0);
    let drain = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a");

    vault.down.store(true, Ordering::SeqCst);
    let failed = drain.drain_once(t0).await.unwrap();
    assert_eq!((failed.claimed, failed.retried), (1, 1));
    assert_eq!(queue.len(), 1);
    let row = queue.rows.lock().unwrap()[0].clone();
    assert!(row.last_error.unwrap().contains("503"));
    assert_eq!(row.claimed_until, None, "a failed row stays claimed");
    let first_backoff = chrono::Duration::from_std(FIRST_BACKOFF).unwrap();
    assert_eq!(row.next_attempt_at, t0 + first_backoff);

    vault.down.store(false, Ordering::SeqCst);
    let early = drain.drain_once(t0 + first_backoff / 2).await.unwrap();
    assert_eq!(early.claimed, 0, "retried before its backoff");
    assert!(present(&vault, path).await);

    let due = drain.drain_once(t0 + first_backoff).await.unwrap();
    assert_eq!(due.completed, 1);
    assert!(!present(&vault, path).await);
    assert_eq!(queue.len(), 0);
}

/// A write that was under way can reach the vault after the delete, so the
/// path is looked at again until none can come any more, and what came is
/// deleted too.
#[tokio::test]
async fn a_value_written_after_its_delete_is_deleted_too() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let path = "users/u-1/sub-1/credentials/late";
    put(&vault, path).await;
    let t0 = Utc::now();
    let until = t0 + chrono::Duration::from_std(LATE_WRITE).unwrap();
    queue.enqueue(REALM, path, false, t0);
    queue.late(until);
    let drain = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a");

    let first = drain.drain_once(t0).await.unwrap();
    assert_eq!((first.completed, first.waiting, first.retried), (0, 1, 0));
    assert!(!present(&vault, path).await);

    // It comes late, and is gone by the next look.
    put(&vault, path).await;
    let step = chrono::Duration::from_std(DRAIN_INTERVAL).unwrap();
    let mut now = t0;
    while now + step < until {
        now += step;
        drain.drain_once(now).await.unwrap();
        assert_eq!(queue.len(), 1, "it was given up while a write may come");
    }
    assert!(!present(&vault, path).await);

    // One that is there at the last look is deleted, and looked for again.
    put(&vault, path).await;
    let last = drain.drain_once(until).await.unwrap();
    assert_eq!((last.completed, last.waiting), (0, 1));
    assert!(!present(&vault, path).await);
    let done = drain.drain_once(until + step).await.unwrap();
    assert_eq!((done.completed, done.waiting), (1, 0));
    assert_eq!(queue.len(), 0);
}

/// The same for a whole tree: an entry that comes late, in a folder that was
/// not there before, is deleted, and the row goes when a look finds none.
#[tokio::test]
async fn an_entry_written_into_a_tree_after_its_delete_is_deleted_too() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    put(&vault, "teams/t-1/secrets/a").await;
    put(&vault, "teams/t-10/secrets/a").await;
    let t0 = Utc::now();
    let until = t0 + chrono::Duration::from_std(LATE_WRITE).unwrap();
    let step = chrono::Duration::from_std(DRAIN_INTERVAL).unwrap();
    queue.enqueue(REALM, "teams/t-1/", true, t0);
    queue.late(until);
    let drain = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a");

    let first = drain.drain_once(t0).await.unwrap();
    assert_eq!((first.completed, first.waiting), (0, 1));
    assert!(!present(&vault, "teams/t-1/secrets/a").await);

    let late = "teams/t-1/users/t-1/sub-1/credentials/late";
    put(&vault, late).await;
    let last = drain.drain_once(until).await.unwrap();
    assert_eq!((last.completed, last.waiting), (0, 1));
    assert!(!present(&vault, late).await);

    let done = drain.drain_once(until + step).await.unwrap();
    assert_eq!((done.completed, done.waiting), (1, 0));
    assert_eq!(queue.len(), 0);
    assert!(present(&vault, "teams/t-10/secrets/a").await);
}

/// That a write may still come can be learned while the delete is under way.
#[tokio::test]
async fn a_delete_that_becomes_late_while_it_is_done_stays_owed() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let path = "users/u-1/sub-1/credentials/late";
    put(&vault, path).await;
    let now = Utc::now();
    queue.enqueue(REALM, path, false, now);
    let elsewhere = queue.clone();
    *vault.during.lock().unwrap() = Some(Box::new(move || {
        elsewhere.late(now + chrono::Duration::minutes(1));
    }));
    let report = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a")
        .drain_once(now)
        .await
        .unwrap();
    assert_eq!((report.completed, report.waiting), (0, 1));
    assert_eq!(queue.len(), 1);
}

/// Two nodes draining the same queue at once each take rows the other did
/// not, and every entry is deleted exactly once.
#[tokio::test]
async fn two_nodes_draining_at_once_delete_each_entry_once() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let now = Utc::now();
    let mut paths = Vec::new();
    for i in 0..40 {
        let path = format!("users/u-1/sub-1/credentials/{i}");
        put(&vault, &path).await;
        queue.enqueue(REALM, &path, false, now);
        paths.push(path);
    }
    let a = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a");
    let b = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-b");

    let (ra, rb) = tokio::join!(a.drain_once(now), b.drain_once(now));
    let (ra, rb) = (ra.unwrap(), rb.unwrap());

    assert_eq!(ra.completed + rb.completed, 40, "{ra:?} {rb:?}");
    let mut deleted = vault.deleted.lock().unwrap().clone();
    deleted.sort();
    let before = deleted.len();
    deleted.dedup();
    assert_eq!(before, deleted.len(), "an entry was deleted twice");
    assert_eq!(deleted.len(), 40);
    assert_eq!(queue.len(), 0);
}

/// A claim whose node died holds only for its lease: then another node
/// takes the row and does it.
#[tokio::test]
async fn a_claim_held_by_a_dead_node_lapses_after_its_lease() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let path = "users/u-1/sub-1/credentials/x";
    put(&vault, path).await;
    let t0 = Utc::now();
    queue.enqueue(REALM, path, false, t0);
    // node-a claims and dies.
    let taken = queue.claim("node-a", 10, CLAIM_LEASE, t0).await.unwrap();
    assert_eq!(taken.len(), 1);

    let b = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-b");
    assert_eq!(b.drain_once(t0).await.unwrap().claimed, 0);
    let after =
        t0 + chrono::Duration::from_std(CLAIM_LEASE).unwrap() + chrono::Duration::seconds(1);
    assert_eq!(b.drain_once(after).await.unwrap().completed, 1);
    assert!(!present(&vault, path).await);
}

/// A node so slow that its claim lapsed: another node did the second delete
/// meanwhile, and a secret is in use at that path again.
#[tokio::test]
async fn a_delete_whose_claim_was_lost_during_the_drain_is_not_done() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let now = Utc::now();
    let (first, second) = (
        "users/u-1/sub-1/credentials/1",
        "users/u-1/sub-1/credentials/2",
    );
    for path in [first, second] {
        put(&vault, path).await;
        queue.enqueue(REALM, path, false, now);
    }
    let elsewhere = queue.clone();
    *vault.during.lock().unwrap() = Some(Box::new(move || {
        let mut rows = elsewhere.rows.lock().unwrap();
        rows.retain(|row| row.pending.path != second);
    }));

    VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a")
        .drain_once(now)
        .await
        .unwrap();

    assert!(!present(&vault, first).await);
    assert!(present(&vault, second).await, "a secret in use was deleted");
    assert_eq!(queue.len(), 0);
}

/// A team's or a tenant's whole tree: every entry under the prefix, and
/// nothing beside it.
#[tokio::test]
async fn a_prefix_delete_takes_every_entry_under_it_and_nothing_else() {
    let vault = Arc::new(Vault::default());
    let queue = Arc::new(Queue::default());
    let inside = [
        "teams/t-1/host-states/hubs/ring",
        "teams/t-1/secrets/a/b",
        "teams/t-1/users/t-1/sub-1/credentials/c",
    ];
    let beside = ["teams/t-10/secrets/a", "teams/t-2/secrets/a"];
    for p in inside.iter().chain(beside.iter()) {
        put(&vault, p).await;
    }
    let now = Utc::now();
    queue.enqueue(REALM, "teams/t-1", true, now);

    let report = VaultDeleteDrain::new(vault.clone(), queue.clone(), "node-a")
        .drain_once(now)
        .await
        .unwrap();

    assert_eq!(report.completed, 1);
    for p in inside {
        assert!(!present(&vault, p).await, "{p} is still there");
    }
    for p in beside {
        assert!(present(&vault, p).await, "{p} was deleted");
    }
}

#[test]
fn the_backoff_doubles_from_thirty_seconds_up_to_six_hours() {
    assert_eq!(backoff(0), Duration::from_secs(30));
    assert_eq!(backoff(1), Duration::from_secs(60));
    assert_eq!(backoff(3), Duration::from_secs(240));
    assert_eq!(backoff(20), MAX_BACKOFF);
    assert_eq!(backoff(i32::MAX), MAX_BACKOFF);
}

/// A deleted tenant's tree: its own, and never the realm's or the
/// platform's whole mount.
#[test]
fn a_tenants_owned_tree_is_its_own_and_never_a_whole_shared_mount() {
    use crate::domain::shared_kernel::TenantId;
    let person = TenantId::from_string("u-d7f8170035d349b6b237c391ccc19035").unwrap();
    assert_eq!(
        owned_tree(&person),
        Some((
            REALM.into(),
            "users/u-d7f8170035d349b6b237c391ccc19035/".into()
        ))
    );
    let team = TenantId::from_string("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    assert_eq!(
        owned_tree(&team),
        Some((
            REALM.into(),
            "teams/t-465fa94f-36a6-464b-b82d-88f2bc07b03e/".into()
        ))
    );
    let org = TenantId::from_string("acme").unwrap();
    assert_eq!(
        owned_tree(&org),
        Some(("tenant-acme/kv".into(), String::new()))
    );
    for shared in ["zaru-consumer", "aegis-system"] {
        assert_eq!(
            owned_tree(&TenantId::from_string(shared).unwrap()),
            None,
            "{shared}"
        );
    }
}
