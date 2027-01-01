// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a tenant uses, and its users, agents and runs, for operators (AEGIS
//! ADR-073 §6, clause 8): a part that cannot be read is said to be unread and
//! never 0, the list asks as often for 200 tenants as for one, and nobody but
//! an operator reads any of it.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::admin_tenant_use::TenantUse;
use super::admin_tenants_tests::{served_using, tenant, Registry};
use super::test_support::send;
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantStatus, TenantTier};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::VolumeId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant_use::{
    CountedVolume, ModelUse, TenantAgent, TenantRun, TenantUsePart, TenantUser,
};

const ACME: &str = "/v1/admin/tenants/acme";

/// What `acme` uses; any other tenant uses nothing.
pub(super) const ACME_RUNS: u64 = 3;
pub(super) const ACME_AGENTS: u64 = 7;
pub(super) const ACME_RESERVED: u64 = 2 * 1024 * 1024 * 1024;

/// The model use every tenant is answered.
pub(super) fn model_use() -> Value {
    json!({
        "tokens": 1_230,
        "calls": 4,
        "since": "2026-12-10T00:00:00Z",
        "window_days": 30,
    })
}

/// The stores of a tenant's use, and which of them are away.
#[derive(Default)]
pub(super) struct Uses {
    /// The reads that fail, by the name they are kept under in `reads`.
    pub(super) away: Vec<&'static str>,
    /// Each read asked for, with how many tenants it asked about.
    pub(super) reads: Mutex<Vec<(&'static str, usize)>>,
    /// The volumes of every tenant, with the bytes each holds or `None` when
    /// the storage does not answer.
    volumes: Vec<(CountedVolume, Option<u64>)>,
}

impl Uses {
    fn read(&self, what: &'static str, tenants: usize) -> anyhow::Result<()> {
        self.reads.lock().push((what, tenants));
        anyhow::ensure!(!self.away.contains(&what), "{what} cannot be read");
        Ok(())
    }
}

fn part_name(part: TenantUsePart) -> &'static str {
    match part {
        TenantUsePart::Executions => "executions",
        TenantUsePart::Agents => "agents",
        TenantUsePart::Storage => "storage",
    }
}

#[async_trait::async_trait]
impl TenantUse for Uses {
    async fn tiers(&self, tenants: &[TenantId]) -> anyhow::Result<HashMap<TenantId, TenantTier>> {
        self.read("tiers", tenants.len())?;
        let tier = |slug: &TenantId| match slug.as_str() {
            "aegis-system" => TenantTier::System,
            "t-0123" => TenantTier::Business,
            _ => TenantTier::Pro,
        };
        Ok(tenants.iter().map(|t| (t.clone(), tier(t))).collect())
    }

    async fn counted(
        &self,
        part: TenantUsePart,
        tenants: &[TenantId],
    ) -> anyhow::Result<HashMap<TenantId, u64>> {
        self.read(part_name(part), tenants.len())?;
        let acme = match part {
            TenantUsePart::Executions => ACME_RUNS,
            TenantUsePart::Agents => ACME_AGENTS,
            TenantUsePart::Storage => ACME_RESERVED,
        };
        let used = |slug: &TenantId| if slug.as_str() == "acme" { acme } else { 0 };
        Ok(tenants.iter().map(|t| (t.clone(), used(t))).collect())
    }

    async fn model_use(&self, _: &TenantId) -> anyhow::Result<ModelUse> {
        self.read("model_use", 1)?;
        Ok(ModelUse {
            tokens: 1_230,
            calls: 4,
            since: Some("2026-12-10T00:00:00Z".parse().unwrap()),
        })
    }

    async fn volumes(&self, _: &TenantId) -> anyhow::Result<Vec<CountedVolume>> {
        self.read("volumes", 1)?;
        Ok(self.volumes.iter().map(|(volume, _)| *volume).collect())
    }

    async fn volume_bytes(&self, volume: VolumeId) -> anyhow::Result<u64> {
        self.read("volume_bytes", 1)?;
        let held = self.volumes.iter().find(|(v, _)| v.id == volume);
        held.and_then(|(_, bytes)| *bytes)
            .ok_or_else(|| anyhow::anyhow!("the storage does not answer"))
    }

    async fn users(&self, tenant: &Tenant, limit: i64, _: i64) -> anyhow::Result<Vec<TenantUser>> {
        self.read("users", usize::try_from(limit).unwrap())?;
        Ok(vec![TenantUser {
            user_id: format!("person-of-{}", tenant.slug),
            role: Some("owner".to_string()),
            since: Some(tenant.created_at),
        }])
    }

    async fn agents(
        &self,
        tenant: &TenantId,
        limit: i64,
        _: i64,
    ) -> anyhow::Result<Vec<TenantAgent>> {
        self.read("agents", usize::try_from(limit).unwrap())?;
        let at = "2026-12-03T00:00:00Z".parse().unwrap();
        Ok(vec![TenantAgent {
            id: uuid::Uuid::nil(),
            name: format!("agent-of-{tenant}"),
            status: "active".to_string(),
            created_at: at,
            updated_at: at,
        }])
    }

    async fn runs(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantRun>> {
        self.read("runs", usize::try_from(limit + offset).unwrap())?;
        Ok(vec![TenantRun {
            id: uuid::Uuid::nil(),
            kind: "workflow".to_string(),
            name: format!("flow-of-{tenant}"),
            status: "running".to_string(),
            started_at: "2026-12-04T00:00:00Z".parse().unwrap(),
            completed_at: None,
        }])
    }
}

async fn read(base: &str, path: &str) -> (u16, Value) {
    send(base, &Method::GET, path, &None, Some("readonly")).await
}

/// Each of a tenant's numbers that cannot be read is `null` beside the ones
/// that can, in the list and for one tenant.
#[tokio::test]
async fn a_part_that_cannot_be_read_is_unread_and_not_zero() {
    for (away, field) in [
        ("tiers", "tier"),
        ("executions", "current_executions"),
        ("agents", "current_agents"),
        ("storage", "storage_reserved_bytes"),
        ("model_use", "model_use"),
    ] {
        let uses = Arc::new(Uses {
            away: vec![away],
            ..Uses::default()
        });
        let base = served_using(Registry::of_three(false), uses).await;
        let (status, list) = read(&base, "/v1/admin/tenants").await;
        assert_eq!(status, 200, "{away}: {list}");
        let (status, one) = read(&base, ACME).await;
        assert_eq!(status, 200, "{away}: {one}");
        for shown in [
            "tier",
            "current_executions",
            "current_agents",
            "storage_reserved_bytes",
        ] {
            let listed = list[0].get(shown).expect("the field is there");
            assert_eq!(listed.is_null(), shown == field, "{away}: {shown}");
            // One tenant's tier is read by itself, and decides its limits.
            let single = one.get(shown).expect("the field is there");
            assert_eq!(
                single.is_null(),
                shown == field && shown != "tier",
                "{away}: {shown}"
            );
        }
        assert_eq!(one["model_use"].is_null(), field == "model_use", "{away}");
    }
}

/// 200 tenants are asked about in the same four reads as one.
#[tokio::test]
async fn the_list_takes_as_many_reads_for_200_tenants_as_for_one() {
    for tenants in [1, 200] {
        let registry = Registry::of(
            (0..tenants)
                .map(|n| tenant(&format!("tenant-{n:03}"), "A tenant", TenantStatus::Active))
                .collect(),
        );
        let uses = Arc::new(Uses::default());
        let base = served_using(registry.clone(), uses.clone()).await;
        let (status, list) = read(&base, "/v1/admin/tenants").await;
        assert_eq!(status, 200, "{list}");
        assert_eq!(list.as_array().map(Vec::len), Some(tenants));
        assert_eq!(registry.reads(), 1);
        let mut reads = uses.reads.lock().clone();
        reads.sort_unstable();
        assert_eq!(
            reads,
            [
                ("agents", tenants),
                ("executions", tenants),
                ("storage", tenants),
                ("tiers", tenants),
            ]
        );
    }
}

fn held(bytes: Option<u64>, measurable: bool) -> (CountedVolume, Option<u64>) {
    let id = VolumeId::new();
    (CountedVolume { id, measurable }, bytes)
}

/// What the files take is measured when it is asked for. A volume that
/// cannot be measured is counted as unread, and nothing measured is no 0.
#[tokio::test]
async fn the_bytes_of_a_tenants_files_say_how_many_volumes_were_not_read() {
    for (volumes, expected) in [
        (vec![], json!({"volumes": 0, "unread": 0, "used_bytes": 0})),
        (
            vec![held(Some(100), true), held(Some(23), true)],
            json!({"volumes": 2, "unread": 0, "used_bytes": 123}),
        ),
        (
            vec![
                held(Some(100), true),
                held(None, true),
                held(Some(0), false),
            ],
            json!({"volumes": 3, "unread": 2, "used_bytes": 100}),
        ),
        (
            vec![held(None, true), held(Some(0), false)],
            json!({"volumes": 2, "unread": 2, "used_bytes": null}),
        ),
    ] {
        let uses = Arc::new(Uses {
            volumes,
            ..Uses::default()
        });
        let base = served_using(Registry::of_three(false), uses).await;
        let (status, body) = read(&base, &format!("{ACME}/storage")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, expected);
    }
}

#[tokio::test]
async fn a_tenants_users_agents_and_runs_are_answered_in_pages() {
    let uses = Arc::new(Uses::default());
    let base = served_using(Registry::of_three(false), uses.clone()).await;
    let (status, body) = read(&base, &format!("{ACME}/users")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!([{"user_id": "person-of-acme", "role": "owner", "since": "2026-12-01T00:00:00Z"}])
    );
    let (status, body) = read(&base, &format!("{ACME}/agents")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body[0]["name"], "agent-of-acme");
    let (status, body) = read(&base, &format!("{ACME}/executions?limit=20&offset=40")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!([{
            "id": "00000000-0000-0000-0000-000000000000",
            "kind": "workflow",
            "name": "flow-of-acme",
            "status": "running",
            "started_at": "2026-12-04T00:00:00Z",
            "completed_at": null,
        }])
    );
    assert_eq!(
        *uses.reads.lock(),
        [("users", 50), ("agents", 50), ("runs", 60)]
    );

    for query in ["limit=0", "limit=201", "offset=100001", "status=running"] {
        let (status, body) = read(&base, &format!("{ACME}/executions?{query}")).await;
        assert_eq!(status, 400, "{query}: {body}");
    }
}

/// Who may not read a tenant reads none of its parts, an unknown tenant has
/// none, and a store that is away is an error and no empty list.
#[tokio::test]
async fn the_parts_of_a_tenant_are_refused_like_the_tenant() {
    let uses = Arc::new(Uses {
        away: vec!["volumes", "users", "agents", "runs"],
        ..Uses::default()
    });
    let base = served_using(Registry::of_three(false), uses.clone()).await;
    for part in ["storage", "users", "agents", "executions"] {
        let path = format!("{ACME}/{part}");
        for caller in ["consumer", "tenant", "service"] {
            let (status, body) = send(&base, &Method::GET, &path, &None, Some(caller)).await;
            assert_eq!(status, 403, "{part} as {caller}: {body}");
        }
        let (status, _) = send(&base, &Method::GET, &path, &None, None).await;
        assert_eq!(status, 401, "{part}");
        let (status, body) = read(&base, &format!("/v1/admin/tenants/u-nobody/{part}")).await;
        assert_eq!(status, 404, "{part}: {body}");
        assert!(uses.reads.lock().is_empty(), "{part} was read");

        let (status, body) = read(&base, &path).await;
        assert_eq!(status, 500, "{part}: {body}");
        assert!(body["error"].is_string(), "{part}: {body}");
        uses.reads.lock().clear();
    }
}
