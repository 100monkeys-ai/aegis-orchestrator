// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The tenants, for operators (AEGIS ADR-073 §6, clause 13): who reads them,
//! who suspends one and opens it again, what an answer holds, what becomes of
//! a suspended tenant's runs, and what the routes refuse.

use std::sync::Arc;

use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::admin_tenant_use::TenantUse;
use super::admin_tenant_use_tests::{model_use, Uses, ACME_AGENTS, ACME_RESERVED, ACME_RUNS};
use super::admin_tenant_work::{TenantWork, UnfinishedRun};
use super::admin_tenants::{admin_tenants_router, AdminTenantsState, TenantRegistry};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantStatus, TenantTier};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::SuspensionChange;

const TENANTS: &str = "/v1/admin/tenants";

pub(super) fn tenant(slug: &str, display_name: &str, status: TenantStatus) -> Tenant {
    Tenant {
        slug: TenantId::new(slug).unwrap(),
        display_name: display_name.to_string(),
        status,
        keycloak_realm: format!("realm-of-{slug}"),
        openbao_namespace: format!("namespace-of-{slug}"),
        created_at: "2026-12-01T00:00:00Z".parse().unwrap(),
        updated_at: "2026-12-02T00:00:00Z".parse().unwrap(),
        deleted_at: None,
    }
}

/// A tenant as the list answers it.
fn listed(slug: &str, display_name: &str, status: &str, kind: &str) -> Value {
    let (tier, runs, agents, reserved) = match slug {
        "acme" => ("pro", ACME_RUNS, ACME_AGENTS, ACME_RESERVED),
        "aegis-system" => ("system", 0, 0, 0),
        _ => ("business", 0, 0, 0),
    };
    json!({
        "tier": tier,
        "current_executions": runs,
        "current_agents": agents,
        "storage_reserved_bytes": reserved,
        "slug": slug,
        "display_name": display_name,
        "status": status,
        "kind": kind,
        "created_at": "2026-12-01T00:00:00Z",
        "updated_at": "2026-12-02T00:00:00Z",
    })
}

/// Three tenants, in the order of their slugs, and a count of the reads.
pub(super) struct Registry {
    tenants: Vec<Tenant>,
    reads: Mutex<usize>,
    /// Whether a tier cannot be read.
    tiers_fail: bool,
    /// Each change asked for: the tenant, who asked, and the reason of a
    /// suspension.
    changes: Mutex<Vec<(String, String, Option<String>)>>,
}

impl Registry {
    pub(super) fn of_three(tiers_fail: bool) -> Arc<Self> {
        let tenants = vec![
            tenant("acme", "Acme", TenantStatus::Active),
            tenant("aegis-system", "AEGIS", TenantStatus::Active),
            tenant("t-0123", "A team", TenantStatus::Suspended),
        ];
        Arc::new(Self::holding(tenants, tiers_fail))
    }

    pub(super) fn of(tenants: Vec<Tenant>) -> Arc<Self> {
        Arc::new(Self::holding(tenants, false))
    }

    fn holding(tenants: Vec<Tenant>, tiers_fail: bool) -> Self {
        Self {
            tenants,
            reads: Mutex::new(0),
            tiers_fail,
            changes: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn reads(&self) -> usize {
        *self.reads.lock()
    }
}

#[async_trait::async_trait]
impl TenantRegistry for Registry {
    async fn page(&self, limit: usize, offset: usize) -> anyhow::Result<Vec<Tenant>> {
        *self.reads.lock() += 1;
        Ok(self
            .tenants
            .iter()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn one(&self, tenant: &TenantId) -> anyhow::Result<Option<Tenant>> {
        *self.reads.lock() += 1;
        Ok(self.tenants.iter().find(|t| t.slug == *tenant).cloned())
    }

    async fn tier(&self, tenant: &TenantId) -> anyhow::Result<TenantTier> {
        if self.tiers_fail {
            anyhow::bail!("the subscriptions cannot be read");
        }
        Ok(match tenant.as_str() {
            "aegis-system" => TenantTier::System,
            "t-0123" => TenantTier::Business,
            _ => TenantTier::Pro,
        })
    }

    async fn set_suspended(
        &self,
        tenant: &TenantId,
        by: &str,
        reason: Option<&str>,
    ) -> anyhow::Result<SuspensionChange> {
        self.changes.lock().push((
            tenant.as_str().to_string(),
            by.to_string(),
            reason.map(str::to_string),
        ));
        let Some(held) = self.tenants.iter().find(|t| t.slug == *tenant) else {
            return Ok(SuspensionChange::NoSuchTenant);
        };
        let suspended = held.status == TenantStatus::Suspended;
        Ok(if suspended == reason.is_some() {
            SuspensionChange::Unchanged
        } else {
            SuspensionChange::Changed
        })
    }
}

/// A tenant's unfinished runs, and what was done with them, in order.
#[derive(Default)]
struct Work {
    runs: Mutex<Vec<UnfinishedRun>>,
    /// Runs that cannot be ended.
    stuck: Vec<UnfinishedRun>,
    /// A run that comes on record while the others are being ended.
    late: Mutex<Option<UnfinishedRun>>,
    /// Whether the runs cannot be read.
    unread: bool,
    done: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl TenantWork for Work {
    fn closed(&self, tenant: &TenantId, reason: &str) {
        self.done.lock().push(format!("closed {tenant}: {reason}"));
    }

    fn deleted(&self, _: &TenantId) {
        unreachable!("no operator's route deletes a tenant")
    }

    async fn unfinished(&self, _: &TenantId) -> anyhow::Result<Vec<UnfinishedRun>> {
        if self.unread {
            anyhow::bail!("the runs cannot be read");
        }
        Ok(self.runs.lock().clone())
    }

    async fn end(&self, _: &TenantId, run: UnfinishedRun) -> anyhow::Result<()> {
        self.done.lock().push(format!("{run:?}"));
        if let Some(late) = self.late.lock().take() {
            self.runs.lock().push(late);
        }
        if self.stuck.contains(&run) {
            anyhow::bail!("the engine does not answer");
        }
        self.runs.lock().retain(|held| *held != run);
        Ok(())
    }
}

async fn served(registry: Option<Arc<Registry>>) -> String {
    served_with(registry, Arc::new(Work::default())).await
}

async fn served_with(registry: Option<Arc<Registry>>, work: Arc<Work>) -> String {
    let uses = registry.is_some().then(|| Arc::new(Uses::default()));
    served_over(registry, uses, work).await
}

pub(super) async fn served_using(registry: Arc<Registry>, uses: Arc<Uses>) -> String {
    served_over(Some(registry), Some(uses), Arc::new(Work::default())).await
}

async fn served_over(
    registry: Option<Arc<Registry>>,
    uses: Option<Arc<Uses>>,
    work: Arc<Work>,
) -> String {
    serve(
        admin_tenants_router(AdminTenantsState {
            tenants: registry.map(|registry| registry as Arc<dyn TenantRegistry>),
            uses: uses.map(|uses| uses as Arc<dyn TenantUse>),
            work,
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), "tenant:read tenant:list"),
            (
                "tenant",
                tenant_user("u-2", "acme"),
                "tenant:read tenant:list",
            ),
            ("service", service_account(), "tenant:read tenant:list"),
        ])),
        None,
    )
    .await
}

/// The answers are compared whole, so neither a tenant's realm nor its
/// namespace in the vault is in one, for any role.
#[tokio::test]
async fn every_operator_role_reads_the_tenants_and_no_one_else_does() {
    let registry = Registry::of_three(false);
    let base = served(Some(registry.clone())).await;
    let one = format!("{TENANTS}/acme");
    for role in ["admin", "operator", "readonly"] {
        let (status, headers, body) =
            send_with_headers(&base, &Method::GET, TENANTS, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(headers["cache-control"], "no-store", "{role}");
        assert_eq!(
            body,
            json!([
                listed("acme", "Acme", "active", "enterprise"),
                listed("aegis-system", "AEGIS", "active", "system"),
                listed("t-0123", "A team", "suspended", "team"),
            ]),
            "{role}"
        );

        let (status, body) = send(&base, &Method::GET, &one, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        let mut acme = listed("acme", "Acme", "active", "enterprise");
        acme["model_use"] = model_use();
        acme["max_concurrent_executions"] = json!(10);
        acme["max_agents"] = json!(50);
        acme["max_storage_gb"] = json!(25.0);
        assert_eq!(body, acme, "{role}");
    }
    assert_eq!(*registry.reads.lock(), 6);

    for path in [TENANTS, one.as_str()] {
        for caller in ["consumer", "tenant", "service"] {
            let (status, body) = send(&base, &Method::GET, path, &None, Some(caller)).await;
            assert_eq!(status, 403, "{path} as {caller}: {body}");
            assert_eq!(body["error"], "operator_required", "{caller}");
        }
        let (status, _) = send(&base, &Method::GET, path, &None, None).await;
        assert_eq!(status, 401, "{path}");
    }
    assert_eq!(*registry.reads.lock(), 6, "a refused caller reads nothing");
}

/// A tenant is answered with the tier it is held to now and that tier's
/// limits; the platform's own tenant has none.
#[tokio::test]
async fn one_tenant_is_answered_with_its_tier_and_that_tiers_limits() {
    let base = served(Some(Registry::of_three(false))).await;
    let path = format!("{TENANTS}/t-0123");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    let mut team = listed("t-0123", "A team", "suspended", "team");
    team["model_use"] = model_use();
    team["max_concurrent_executions"] = json!(25);
    team["max_agents"] = json!(200);
    team["max_storage_gb"] = json!(50.0);
    assert_eq!(body, team);

    let path = format!("{TENANTS}/aegis-system");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    let mut system = listed("aegis-system", "AEGIS", "active", "system");
    system["model_use"] = model_use();
    system["max_concurrent_executions"] = Value::Null;
    system["max_agents"] = Value::Null;
    system["max_storage_gb"] = Value::Null;
    assert_eq!(body, system);
}

/// A tier is never guessed: when it cannot be read the tenant is not
/// answered as if it were on some plan.
#[tokio::test]
async fn a_tenant_whose_tier_cannot_be_read_is_not_answered_with_a_guess() {
    let base = served(Some(Registry::of_three(true))).await;
    let path = format!("{TENANTS}/acme");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 500, "{body}");
    assert!(body.get("tier").is_none(), "{body}");
    assert!(body.get("max_agents").is_none(), "{body}");

    // The list reads its tiers by itself, so it is still answered.
    let (status, body) = send(&base, &Method::GET, TENANTS, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.as_array().map(Vec::len), Some(3), "{body}");
}

#[tokio::test]
async fn the_list_is_paged_and_a_request_the_routes_cannot_serve_is_refused() {
    let registry = Registry::of_three(false);
    let base = served(Some(registry.clone())).await;
    let path = format!("{TENANTS}?limit=1&offset=2");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!([listed("t-0123", "A team", "suspended", "team")])
    );
    let path = format!("{TENANTS}?limit=1000&offset=3");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!([]));
    assert_eq!(*registry.reads.lock(), 2);

    for query in [
        "limit=0",
        "limit=1001",
        "limit=-1",
        "offset=-1",
        "offset=100001",
        "status=active",
    ] {
        let path = format!("{TENANTS}?{query}");
        let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{query}: {body}");
    }
    // No tenant's id has a capital letter.
    let path = format!("{TENANTS}/Acme");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        *registry.reads.lock(),
        2,
        "a refused request read the tenants"
    );

    let path = format!("{TENANTS}/u-nobody");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], "not_found", "{body}");
}

fn suspend(slug: &str) -> String {
    format!("{TENANTS}/{slug}/suspend")
}

fn resume(slug: &str) -> String {
    format!("{TENANTS}/{slug}/resume")
}

fn because(reason: &str) -> Option<Value> {
    Some(json!({ "reason": reason }))
}

/// The tenant is closed before its runs are listed, and a run that comes on
/// record meanwhile is ended too.
#[tokio::test]
async fn a_suspended_tenant_is_closed_and_then_every_run_of_it_is_ended() {
    let workflow = UnfinishedRun::Workflow(ExecutionId::new());
    let agent = UnfinishedRun::Agent(ExecutionId::new());
    let late = UnfinishedRun::Agent(ExecutionId::new());
    let registry = Registry::of_three(false);
    let work = Arc::new(Work {
        runs: Mutex::new(vec![workflow, agent]),
        late: Mutex::new(Some(late)),
        ..Work::default()
    });
    let base = served_with(Some(registry.clone()), work.clone()).await;
    let (status, body) = send(
        &base,
        &Method::POST,
        &suspend("acme"),
        &because("  abuse  "),
        Some("operator"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({"slug": "acme", "status": "suspended", "changed": true, "runs_ended": 3})
    );
    assert_eq!(
        *registry.changes.lock(),
        [(
            "acme".to_string(),
            operator(AegisRole::Operator).sub,
            Some("abuse".to_string())
        )]
    );
    assert_eq!(
        *work.done.lock(),
        [
            "closed acme: abuse".to_string(),
            format!("{workflow:?}"),
            format!("{agent:?}"),
            format!("{late:?}"),
        ]
    );
}

/// Runs that go on are never told as ended, and suspending again tries them
/// again: a tenant that is suspended already has its runs ended too.
#[tokio::test]
async fn runs_that_could_not_be_ended_are_told_and_tried_again() {
    let (stuck, other) = (
        UnfinishedRun::Workflow(ExecutionId::new()),
        UnfinishedRun::Agent(ExecutionId::new()),
    );
    let work = Arc::new(Work {
        runs: Mutex::new(vec![stuck, other]),
        stuck: vec![stuck],
        ..Work::default()
    });
    let base = served_with(Some(Registry::of_three(false)), work.clone()).await;
    for ended in [2, 1] {
        let (status, body) = send(
            &base,
            &Method::POST,
            &suspend("t-0123"),
            &because("abuse"),
            Some("admin"),
        )
        .await;
        assert_eq!(status, 500, "{body}");
        assert_eq!(body["error"], "runs_left", "{body}");
        assert_eq!(body["runs_left"], 1, "{body}");
        let tried = work.done.lock().drain(..).count();
        assert_eq!(tried, 1 + ended, "closed, then each run left was tried");
    }

    let work = Arc::new(Work {
        unread: true,
        ..Work::default()
    });
    let base = served_with(Some(Registry::of_three(false)), work).await;
    let (status, body) = send(
        &base,
        &Method::POST,
        &suspend("acme"),
        &because("abuse"),
        Some("admin"),
    )
    .await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "runs_unread", "{body}");
}

#[tokio::test]
async fn a_tenant_is_opened_again_and_no_run_is_touched() {
    let registry = Registry::of_three(false);
    let work = Arc::new(Work::default());
    let base = served_with(Some(registry.clone()), work.clone()).await;
    for (slug, changed) in [("t-0123", true), ("acme", false)] {
        let (status, body) =
            send(&base, &Method::POST, &resume(slug), &None, Some("operator")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body,
            json!({"slug": slug, "status": "active", "changed": changed})
        );
    }
    let by = operator(AegisRole::Operator).sub;
    assert_eq!(
        *registry.changes.lock(),
        [
            ("t-0123".to_string(), by.clone(), None),
            ("acme".to_string(), by, None),
        ]
    );
    assert!(work.done.lock().is_empty());
}

/// Neither route changes anything for a caller or a request it refuses.
#[tokio::test]
async fn suspending_and_resuming_take_the_operator_role_a_reason_and_a_customers_tenant() {
    let registry = Registry::of_three(false);
    let work = Arc::new(Work::default());
    let base = served_with(Some(registry.clone()), work.clone()).await;
    for path in [suspend("acme"), resume("acme")] {
        for (caller, error) in [
            ("readonly", "operator_role_required"),
            ("consumer", "operator_required"),
            ("tenant", "operator_required"),
            ("service", "operator_required"),
        ] {
            let (status, body) =
                send(&base, &Method::POST, &path, &because("abuse"), Some(caller)).await;
            assert_eq!(status, 403, "{path} as {caller}: {body}");
            assert_eq!(body["error"], error, "{path} as {caller}");
        }
        let (status, _) = send(&base, &Method::POST, &path, &because("abuse"), None).await;
        assert_eq!(status, 401, "{path}");
    }
    for body in [
        None,
        Some(json!({})),
        because("   "),
        because(&"x".repeat(1_001)),
        Some(json!({"reason": "abuse", "until": "2027-01-01"})),
    ] {
        let (status, answer) =
            send(&base, &Method::POST, &suspend("acme"), &body, Some("admin")).await;
        assert_eq!(status, 400, "{body:?}: {answer}");
    }
    for slug in ["aegis-system", "zaru-consumer"] {
        for path in [suspend(slug), resume(slug)] {
            let (status, body) = send(
                &base,
                &Method::POST,
                &path,
                &because("abuse"),
                Some("admin"),
            )
            .await;
            assert_eq!(status, 409, "{path}: {body}");
            assert_eq!(body["error"], "platform_tenant", "{path}");
        }
    }
    assert!(registry.changes.lock().is_empty());

    for path in [suspend("u-nobody"), resume("u-nobody")] {
        let (status, body) = send(
            &base,
            &Method::POST,
            &path,
            &because("abuse"),
            Some("admin"),
        )
        .await;
        assert_eq!(status, 404, "{path}: {body}");
    }
    assert!(work.done.lock().is_empty(), "an unknown tenant was closed");

    let base = served(None).await;
    for path in [suspend("acme"), resume("acme")] {
        let (status, _) = send(
            &base,
            &Method::POST,
            &path,
            &because("abuse"),
            Some("admin"),
        )
        .await;
        assert_eq!(status, 503, "{path}");
    }
}

#[tokio::test]
async fn the_tenants_are_only_read_here_and_a_node_without_a_database_says_so() {
    let registry = Registry::of_three(false);
    let base = served(Some(registry.clone())).await;
    let one = format!("{TENANTS}/acme");
    for path in [TENANTS, one.as_str()] {
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let (status, _) = send(&base, &method, path, &None, Some("admin")).await;
            assert_eq!(status, 405, "{method} {path}");
        }
    }
    assert_eq!(*registry.reads.lock(), 0);

    let base = served(None).await;
    for path in [TENANTS, one.as_str()] {
        let (status, _) = send(&base, &Method::GET, path, &None, Some("admin")).await;
        assert_eq!(status, 503, "{path}");
        let (status, _) = send(&base, &Method::GET, path, &None, Some("consumer")).await;
        assert_eq!(status, 403, "{path}: the role is checked first");
    }
}
