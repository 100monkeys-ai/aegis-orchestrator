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
    webhooks: HashSet<(String, String)>,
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
    async fn webhook_source_exists(&self, tenant: &str, name: &str) -> anyhow::Result<bool> {
        Ok(self
            .webhooks
            .contains(&(tenant.to_string(), name.to_string())))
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
        EntryKind::WebhookSource("gh".into())
    );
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
            format!("{team_root}/host-states/hubs/ring"),
        ),
        (realm.to_string(), "clients/client-1/tokens/abc".to_string()),
        (realm.to_string(), "stray/entry".to_string()),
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
        webhooks: HashSet::from([(TEAM.to_string(), "kept".to_string())]),
        failing: false,
    });
    let reconcile = VaultOrphans::new(store.clone(), owners);

    let dry = reconcile.run(false).await.unwrap();
    assert_eq!(dry.orphaned, 4, "{dry:?}");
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
    assert_eq!(count(&dry, "webhook_source", TEAM, Outcome::Orphaned), 1);
    assert_eq!(count(&dry, "credential_binding", ORG, Outcome::Orphaned), 1);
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
    for name in ["edge-hub", "kept", "gone", "sub-1", "client-1", "stray"] {
        assert!(!shown.contains(name), "the report names {name}: {shown}");
    }

    let applied = reconcile.run(true).await.unwrap();
    assert_eq!((applied.orphaned, applied.deleted), (4, 4), "{applied:?}");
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
