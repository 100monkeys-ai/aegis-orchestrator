// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/tenants` and `GET /v1/admin/tenants/{slug}` (AEGIS ADR-073
//! §6, clause 13): who reads the tenants, what an answer holds, and what the
//! routes refuse.

use std::sync::Arc;

use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::admin_tenants::{admin_tenants_router, AdminTenantsState, TenantRegistry};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantStatus, TenantTier};
use aegis_orchestrator_core::domain::tenant::TenantId;

const TENANTS: &str = "/v1/admin/tenants";

fn tenant(slug: &str, display_name: &str, status: TenantStatus) -> Tenant {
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
    json!({
        "slug": slug,
        "display_name": display_name,
        "status": status,
        "kind": kind,
        "created_at": "2026-12-01T00:00:00Z",
        "updated_at": "2026-12-02T00:00:00Z",
    })
}

/// Three tenants, in the order of their slugs, and a count of the reads.
struct Registry {
    tenants: Vec<Tenant>,
    reads: Mutex<usize>,
    /// Whether a tier cannot be read.
    tiers_fail: bool,
}

impl Registry {
    fn of_three(tiers_fail: bool) -> Arc<Self> {
        Arc::new(Self {
            tenants: vec![
                tenant("acme", "Acme", TenantStatus::Active),
                tenant("aegis-system", "AEGIS", TenantStatus::Active),
                tenant("t-0123", "A team", TenantStatus::Suspended),
            ],
            reads: Mutex::new(0),
            tiers_fail,
        })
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
}

async fn served(registry: Option<Arc<Registry>>) -> String {
    serve(
        admin_tenants_router(AdminTenantsState {
            tenants: registry.map(|registry| registry as Arc<dyn TenantRegistry>),
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), "tenant:read tenant:list"),
            ("tenant", tenant_user("u-2", "acme"), "tenant:read tenant:list"),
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
        acme["tier"] = json!("pro");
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
    team["tier"] = json!("business");
    team["max_concurrent_executions"] = json!(25);
    team["max_agents"] = json!(200);
    team["max_storage_gb"] = json!(50.0);
    assert_eq!(body, team);

    let path = format!("{TENANTS}/aegis-system");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    let mut system = listed("aegis-system", "AEGIS", "active", "system");
    system["tier"] = json!("system");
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

    // The list holds no tier, so it is still answered.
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
    assert_eq!(body, json!([listed("t-0123", "A team", "suspended", "team")]));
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
    assert_eq!(*registry.reads.lock(), 2, "a refused request read the tenants");

    let path = format!("{TENANTS}/u-nobody");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], "not_found", "{body}");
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
