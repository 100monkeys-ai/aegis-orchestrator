// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orphan reconciliation deletes an entry only when its owner provably
//! does not exist, keeps and reports everything else, never walks the
//! platform's mount, and run again finds nothing more.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use super::*;
use crate::domain::secrets::{SecretStore, SensitiveString};
use crate::infrastructure::secrets_manager::TestSecretStore;

const PERSON: &str = "u-d7f8170035d349b6b237c391ccc19035";
const TEAM: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
const ORG: &str = "acme";

#[derive(Default)]
struct Owners {
    bindings: HashSet<Uuid>,
    runs: HashMap<Uuid, RunState>,
    webhooks: HashSet<(String, String, Option<Uuid>)>,
    failing: bool,
}

#[async_trait]
impl VaultOwners for Owners {
    async fn organisation_tenants(&self) -> anyhow::Result<Vec<String>> {
        Ok(vec![
            ORG.to_string(),
            "zaru-consumer".to_string(),
            "aegis-system".to_string(),
        ])
    }
    async fn credential_binding_exists(&self, id: Uuid) -> anyhow::Result<bool> {
        if self.failing {
            anyhow::bail!("the database is unreachable");
        }
        Ok(self.bindings.contains(&id))
    }
    async fn run_state(&self, id: Uuid) -> anyhow::Result<RunState> {
        Ok(self.runs.get(&id).copied().unwrap_or(RunState::Missing))
    }
    async fn webhook_source_exists(
        &self,
        tenant: &str,
        name: &str,
        secret_id: Option<Uuid>,
    ) -> anyhow::Result<bool> {
        Ok(self
            .webhooks
            .contains(&(tenant.to_string(), name.to_string(), secret_id)))
    }
}

async fn put(store: &TestSecretStore, mount: &str, path: &str) {
    store
        .write(
            mount,
            path,
            HashMap::from([("f".to_string(), SensitiveString::new("v"))]),
        )
        .await
        .unwrap();
}

async fn exists(store: &TestSecretStore, mount: &str, path: &str) -> bool {
    store.read(mount, path).await.is_ok()
}

fn count(report: &Report, kind: &str, tenant: &str, outcome: Outcome) -> usize {
    report
        .rows
        .iter()
        .filter(|r| r.kind == kind && r.tenant == tenant && r.outcome == outcome)
        .map(|r| r.count)
        .sum()
}

#[test]
fn each_kind_is_read_from_its_path() {
    let id = Uuid::new_v4();
    assert_eq!(
        classify(PERSON, &format!("sub-1/credentials/{id}")),
        EntryKind::CredentialBinding(id)
    );
    assert_eq!(
        classify(TEAM, &format!("users/{TEAM}/sub-1/credentials/{id}")),
        EntryKind::CredentialBinding(id)
    );
    assert_eq!(
        classify(ORG, &format!("users/{ORG}/sub-1/executions/{id}")),
        EntryKind::ExecutionToken(id)
    );
    assert_eq!(
        classify(TEAM, "webhooks/gh"),
        EntryKind::WebhookSource("gh".into(), None)
    );
    assert_eq!(
        classify(TEAM, &format!("webhooks/gh/{id}")),
        EntryKind::WebhookSource("gh".into(), Some(id))
    );
    assert_eq!(classify(TEAM, "webhooks/gh/not-a-uuid"), EntryKind::Unknown);
    assert_eq!(
        classify(TEAM, "host-states/hubs/ring"),
        EntryKind::HostStateSecret
    );
    assert_eq!(classify(PERSON, "secrets/a/b"), EntryKind::WorkspaceSecret);
    assert_eq!(
        classify(PERSON, &format!("pending-secret-writes/{id}")),
        EntryKind::StagedWrite
    );
    // Another tenant's people, a malformed id, an unknown layout.
    assert_eq!(
        classify(TEAM, &format!("users/{ORG}/sub-1/credentials/{id}")),
        EntryKind::Unknown
    );
    assert_eq!(
        classify(PERSON, "sub-1/credentials/not-a-uuid"),
        EntryKind::Unknown
    );
    assert_eq!(classify(PERSON, "something/else"), EntryKind::Unknown);
    assert_eq!(classify(PERSON, "a//b"), EntryKind::Unknown);
}

#[tokio::test]
async fn only_entries_whose_owner_is_gone_are_deleted_and_a_second_run_finds_none() {
    let store = Arc::new(TestSecretStore::new());
    let (kept_binding, gone_binding) = (Uuid::new_v4(), Uuid::new_v4());
    let (live_run, finished_run, gone_run) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (kept_secret, gone_secret) = (Uuid::new_v4(), Uuid::new_v4());
    let realm = REALM_MOUNT;
    let person_root = format!("users/{PERSON}");
    let team_root = format!("teams/{TEAM}");
    let kept = [
        (
            realm.to_string(),
            format!("{person_root}/sub-1/credentials/{kept_binding}"),
        ),
        (
            realm.to_string(),
            format!("{person_root}/sub-1/executions/{live_run}"),
        ),
        (
            realm.to_string(),
            format!("{person_root}/sub-1/executions/{finished_run}"),
        ),
        (
            realm.to_string(),
            format!("{person_root}/host-states/edge-hub"),
        ),
        (realm.to_string(), format!("{person_root}/secrets/app/db")),
        (
            realm.to_string(),
            format!("{person_root}/pending-secret-writes/{}", Uuid::new_v4()),
        ),
        (realm.to_string(), format!("{team_root}/webhooks/kept")),
        (
            realm.to_string(),
            format!("{team_root}/webhooks/moved/{kept_secret}"),
        ),
        (
            realm.to_string(),
            format!("{team_root}/host-states/hubs/ring"),
        ),
        (realm.to_string(), "clients/client-1/tokens/abc".to_string()),
        (realm.to_string(), "users/stray-entry".to_string()),
        (realm.to_string(), format!("{person_root}/not/a/kind")),
        (
            "aegis-system/kv".to_string(),
            format!("platform/{gone_binding}"),
        ),
    ];
    let orphaned = [
        (
            realm.to_string(),
            format!("{person_root}/sub-1/credentials/{gone_binding}"),
        ),
        (
            realm.to_string(),
            format!("{person_root}/sub-1/executions/{gone_run}"),
        ),
        (realm.to_string(), format!("{team_root}/webhooks/gone")),
        // Two places a source no longer keeps its secret at.
        (realm.to_string(), format!("{team_root}/webhooks/moved")),
        (
            realm.to_string(),
            format!("{team_root}/webhooks/moved/{gone_secret}"),
        ),
        // The realm's own tenant keeps its people's paths in its mount
        // under users/zaru-consumer/.
        (
            realm.to_string(),
            format!("users/zaru-consumer/sub-3/credentials/{}", Uuid::new_v4()),
        ),
        (
            format!("tenant-{ORG}/kv"),
            format!("users/{ORG}/sub-2/credentials/{}", Uuid::new_v4()),
        ),
    ];
    for (mount, path) in kept.iter().chain(orphaned.iter()) {
        put(&store, mount, path).await;
    }
    let owners = Arc::new(Owners {
        bindings: HashSet::from([kept_binding]),
        runs: HashMap::from([
            (live_run, RunState::Unfinished),
            (finished_run, RunState::Finished),
        ]),
        webhooks: HashSet::from([
            (TEAM.to_string(), "kept".to_string(), None),
            (TEAM.to_string(), "moved".to_string(), Some(kept_secret)),
        ]),
        failing: false,
    });
    let reconcile = VaultOrphans::new(store.clone(), owners);

    let dry = reconcile.run(false).await.unwrap();
    assert_eq!(dry.orphaned, 7, "{dry:?}");
    assert_eq!(dry.deleted, 0);
    for (mount, path) in kept.iter().chain(orphaned.iter()) {
        assert!(
            exists(&store, mount, path).await,
            "a dry run deleted {path}"
        );
    }
    assert_eq!(
        count(&dry, "credential_binding", PERSON, Outcome::Orphaned),
        1
    );
    assert_eq!(count(&dry, "credential_binding", PERSON, Outcome::Owned), 1);
    assert_eq!(
        count(&dry, "execution_token", PERSON, Outcome::RunFinished),
        1
    );
    assert_eq!(count(&dry, "webhook_source", TEAM, Outcome::Orphaned), 3);
    assert_eq!(count(&dry, "webhook_source", TEAM, Outcome::Owned), 2);
    assert_eq!(count(&dry, "credential_binding", ORG, Outcome::Orphaned), 1);
    assert_eq!(
        count(
            &dry,
            "credential_binding",
            "zaru-consumer",
            Outcome::Orphaned
        ),
        1
    );
    assert_eq!(
        count(&dry, "host_state_secret", TEAM, Outcome::NotReconciled),
        1
    );
    assert_eq!(
        count(
            &dry,
            "client_secret",
            "zaru-consumer",
            Outcome::NotReconciled
        ),
        1
    );
    assert_eq!(
        count(&dry, "unknown", "zaru-consumer", Outcome::Undetermined),
        1
    );
    assert_eq!(count(&dry, "unknown", PERSON, Outcome::Undetermined), 1);
    assert!(
        !dry.rows.iter().any(|r| r.tenant == "aegis-system"),
        "the platform's mount was walked: {dry:?}"
    );
    let shown = serde_json::to_string(&dry).unwrap();
    for name in [
        "edge-hub",
        "kept",
        "gone",
        "sub-1",
        "client-1",
        "stray-entry",
    ] {
        assert!(!shown.contains(name), "the report names {name}: {shown}");
    }

    let applied = reconcile.run(true).await.unwrap();
    assert_eq!((applied.orphaned, applied.deleted), (7, 7), "{applied:?}");
    for (mount, path) in &kept {
        assert!(exists(&store, mount, path).await, "{path} was deleted");
    }
    for (mount, path) in &orphaned {
        assert!(!exists(&store, mount, path).await, "{path} is still there");
    }

    let again = reconcile.run(false).await.unwrap();
    assert_eq!(again.orphaned, 0, "{again:?}");
}

#[tokio::test]
async fn an_owner_that_cannot_be_read_keeps_its_entry() {
    let store = Arc::new(TestSecretStore::new());
    let path = format!("users/{PERSON}/sub-1/credentials/{}", Uuid::new_v4());
    put(&store, REALM_MOUNT, &path).await;
    let reconcile = VaultOrphans::new(
        store.clone(),
        Arc::new(Owners {
            failing: true,
            ..Default::default()
        }),
    );

    let report = reconcile.run(true).await.unwrap();

    assert_eq!(report.deleted, 0, "{report:?}");
    assert_eq!(
        count(&report, "credential_binding", PERSON, Outcome::Undetermined),
        1
    );
    assert!(exists(&store, REALM_MOUNT, &path).await);
}

/// A store that refuses to list one mount, as OpenBao refuses a mount the
/// platform's policy does not admit (403), and is otherwise the test store.
struct RefusingMount {
    inner: TestSecretStore,
    refused: &'static str,
    /// Also refuse listing this mount's root, as the deployed policy does
    /// for the realm mount (it admits users/*, teams/* and clients/* only).
    refused_root: Option<&'static str>,
}

#[async_trait]
impl SecretStore for RefusingMount {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, crate::domain::secrets::SecretsError> {
        self.inner.read(engine, path).await
    }
    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), crate::domain::secrets::SecretsError> {
        self.inner.write(engine, path, secret).await
    }
    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<crate::domain::secrets::DomainDynamicSecret, crate::domain::secrets::SecretsError>
    {
        self.inner.generate_dynamic(engine, role).await
    }
    async fn renew_lease(
        &self,
        lease_id: &str,
        increment: std::time::Duration,
    ) -> Result<std::time::Duration, crate::domain::secrets::SecretsError> {
        self.inner.renew_lease(lease_id, increment).await
    }
    async fn revoke_lease(
        &self,
        lease_id: &str,
    ) -> Result<(), crate::domain::secrets::SecretsError> {
        self.inner.revoke_lease(lease_id).await
    }
    async fn transit_sign(
        &self,
        key_name: &str,
        data: &[u8],
    ) -> Result<String, crate::domain::secrets::SecretsError> {
        self.inner.transit_sign(key_name, data).await
    }
    async fn transit_verify(
        &self,
        key_name: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, crate::domain::secrets::SecretsError> {
        self.inner.transit_verify(key_name, data, signature).await
    }
    async fn transit_encrypt(
        &self,
        key_name: &str,
        plaintext: &[u8],
    ) -> Result<String, crate::domain::secrets::SecretsError> {
        self.inner.transit_encrypt(key_name, plaintext).await
    }
    async fn transit_decrypt(
        &self,
        key_name: &str,
        ciphertext: &str,
    ) -> Result<Vec<u8>, crate::domain::secrets::SecretsError> {
        self.inner.transit_decrypt(key_name, ciphertext).await
    }
    async fn delete(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<(), crate::domain::secrets::SecretsError> {
        self.inner.delete(engine, path).await
    }
    async fn list(
        &self,
        engine: &str,
        prefix: &str,
    ) -> Result<Vec<String>, crate::domain::secrets::SecretsError> {
        if engine == self.refused || (Some(engine) == self.refused_root && prefix.is_empty()) {
            return Err(crate::domain::secrets::SecretsError::ConfigError(
                "403 permission denied".to_string(),
            ));
        }
        self.inner.list(engine, prefix).await
    }
}

/// An organisation's mount the platform may not list is reported as
/// undetermined, and the rest of the walk goes on: one unreadable mount
/// neither stops the reconciliation nor deletes anything in it.
#[tokio::test]
async fn an_organisation_mount_that_cannot_be_listed_is_reported_and_the_walk_goes_on() {
    let inner = TestSecretStore::new();
    let gone = format!("users/{PERSON}/sub-1/credentials/{}", Uuid::new_v4());
    put(&inner, REALM_MOUNT, &gone).await;
    let store = Arc::new(RefusingMount {
        inner,
        refused: "tenant-acme/kv",
        refused_root: None,
    });
    let reconcile = VaultOrphans::new(store.clone(), Arc::new(Owners::default()));

    let report = reconcile.run(true).await.unwrap();

    assert_eq!(
        count(&report, "mount", ORG, Outcome::Undetermined),
        1,
        "{report:?}"
    );
    assert_eq!((report.orphaned, report.deleted), (1, 1), "{report:?}");
    assert!(store.inner.read(REALM_MOUNT, &gone).await.is_err());
}

/// The periodic check only counts: it deletes nothing, and answers how many
/// entries have no owner so the duty can alert when that is above zero.
#[tokio::test]
async fn the_periodic_check_counts_and_never_deletes() {
    let store = Arc::new(TestSecretStore::new());
    let gone = format!("users/{PERSON}/sub-1/credentials/{}", Uuid::new_v4());
    put(&store, REALM_MOUNT, &gone).await;
    let reconcile = VaultOrphans::new(store.clone(), Arc::new(Owners::default()));

    assert_eq!(reconcile.check().await.unwrap(), 1);
    assert!(
        exists(&store, REALM_MOUNT, &gone).await,
        "the check deleted"
    );
    assert_eq!(reconcile.check().await.unwrap(), 1);
}

/// The deployed policy admits listing the realm mount's `users/`, `teams/`
/// and `clients/` trees, never its root (production, 2026-12-11: the dry
/// run failed with 403). The walk reads the three trees and finds what is
/// in each.
#[tokio::test]
async fn the_realm_mount_is_walked_by_its_admitted_trees_never_its_root() {
    let inner = TestSecretStore::new();
    let gone = format!("users/{PERSON}/sub-1/credentials/{}", Uuid::new_v4());
    put(&inner, REALM_MOUNT, &gone).await;
    put(
        &inner,
        REALM_MOUNT,
        "teams/t-465fa94f-36a6-464b-b82d-88f2bc07b03e/host-states/x",
    )
    .await;
    put(&inner, REALM_MOUNT, "clients/zaru-web").await;
    let store = Arc::new(RefusingMount {
        inner,
        refused: "none",
        refused_root: Some(REALM_MOUNT),
    });
    let reconcile = VaultOrphans::new(store.clone(), Arc::new(Owners::default()));

    let report = reconcile
        .run(false)
        .await
        .expect("the root is never listed");

    assert_eq!(report.orphaned, 1, "{report:?}");
    let total: usize = report.rows.iter().map(|r| r.count).sum();
    assert_eq!(total, 3, "an entry in each of the three trees: {report:?}");
}
