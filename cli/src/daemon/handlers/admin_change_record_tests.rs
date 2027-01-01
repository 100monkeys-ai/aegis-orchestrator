// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Every change made over `/v1/admin/*` leaves one row in
//! `admin_audit_log` (AEGIS ADR-073, clause 10; aa ITEM-235): who made it,
//! what it did, to what, and the record before and after.
//!
//! The routes are driven over HTTP, beneath the daemon's authentication
//! layers, on a real PostgreSQL with the migrations this binary ships. CI
//! sets `AEGIS_TEST_POSTGRES_URL`; without it the tests say they were skipped
//! and pass.

use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::PgPool;

use super::usage_meter_tests::TestDb;
use super::{admin_rate_limit_router, AdminRateLimitState, RateLimitOverrideStore};
use crate::daemon::handlers::network_grants::{
    admin_network_grants_router, AdminNetworkGrantsState, AnyPublicHostGrantStore,
    PostgresAnyPublicHostGrants,
};
use crate::daemon::handlers::operator_escalations::{
    operator_escalations_router, OperatorEscalationsState,
};
use crate::daemon::handlers::test_support::{
    identity_provider, identity_provider_with_claims, operator, send, serve,
};
use aegis_orchestrator_core::application::operator_escalation_service::{
    OperatorEscalationService, RedeemingKey,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::node_config::OperatorEscalationConfig;
use aegis_orchestrator_core::domain::operator_escalation::{
    audit_action, OperatorEscalation, MINTING_CLIENT_ID,
};
use aegis_orchestrator_core::infrastructure::rate_limit::RateLimitOverrideRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_operator_escalation::PostgresOperatorEscalationRepository;

type Row = (String, String, String, Option<Value>, Option<Value>);

async fn rows(pool: &PgPool) -> Vec<Row> {
    sqlx::query_as(
        "SELECT actor_id, action, target_resource, before_state, after_state \
         FROM admin_audit_log ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .expect("read the audit log")
}

async fn overrides(pool: &PgPool) -> String {
    serve(
        admin_rate_limit_router(AdminRateLimitState {
            store: Some(Arc::new(RateLimitOverrideRepository::new(pool.clone()))
                as Arc<dyn RateLimitOverrideStore>),
        }),
        Some(identity_provider(&[(
            "admin-token",
            operator(AegisRole::Admin),
            "",
        )])),
        None,
    )
    .await
}

fn body(limit: i64) -> Option<Value> {
    Some(json!({
        "user_id": "u-limited",
        "resource_type": "agent_execution",
        "bucket": "daily",
        "limit_value": limit,
    }))
}

#[tokio::test]
async fn setting_and_deleting_an_override_each_leave_one_row() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let base = overrides(&db.pool).await;
    let actor = operator(AegisRole::Admin).sub;
    let path = "/v1/admin/rate-limits/overrides";
    let before = rows(&db.pool).await.len();

    let (status, set) = send(
        &base,
        &reqwest::Method::POST,
        path,
        &body(5),
        Some("admin-token"),
    )
    .await;
    assert_eq!(status, 200, "{set}");
    let id = set["id"].as_str().expect("the override's id").to_string();
    let target = format!("rate_limit_override:{id}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 1, "{log:?}");
    let (by, action, on, was, is) = &log[before];
    assert_eq!(
        (by, action.as_str(), on),
        (&actor, "rate_limit_override.put", &target)
    );
    assert_eq!(was, &None);
    assert_eq!(is.as_ref().unwrap()["limit_value"], 5);
    assert_eq!(is.as_ref().unwrap()["user_id"], "u-limited");

    // Saved again, it is the same record: its row holds what it was.
    let (status, again) = send(
        &base,
        &reqwest::Method::POST,
        path,
        &body(9),
        Some("admin-token"),
    )
    .await;
    assert_eq!(status, 200, "{again}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 2, "{log:?}");
    let (_, _, on, was, is) = &log[before + 1];
    assert_eq!(on, &target);
    assert_eq!(was.as_ref().unwrap()["limit_value"], 5);
    assert_eq!(is.as_ref().unwrap()["limit_value"], 9);

    let (status, gone) = send(
        &base,
        &reqwest::Method::DELETE,
        &format!("{path}/{id}"),
        &None,
        Some("admin-token"),
    )
    .await;
    assert_eq!(status, 200, "{gone}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 3, "{log:?}");
    let (by, action, on, was, is) = &log[before + 2];
    assert_eq!(
        (by, action.as_str(), on),
        (&actor, "rate_limit_override.delete", &target)
    );
    assert_eq!(was.as_ref().unwrap()["limit_value"], 9);
    assert_eq!(is, &None);

    let (status, _) = send(
        &base,
        &reqwest::Method::DELETE,
        &format!("{path}/{id}"),
        &None,
        Some("admin-token"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(
        rows(&db.pool).await.len(),
        before + 3,
        "a delete that found nothing changed nothing"
    );
    db.remove().await;
}

/// A change whose row cannot be written is not made.
#[tokio::test]
async fn an_override_whose_row_cannot_be_written_is_not_set() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let base = overrides(&db.pool).await;
    sqlx::query("ALTER TABLE admin_audit_log RENAME TO admin_audit_log_away")
        .execute(&db.pool)
        .await
        .unwrap();
    let (status, _) = send(
        &base,
        &reqwest::Method::POST,
        "/v1/admin/rate-limits/overrides",
        &body(5),
        Some("admin-token"),
    )
    .await;
    assert_eq!(status, 500);
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM rate_limit_overrides WHERE user_id = 'u-limited'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(held, 0);
    db.remove().await;
}

#[tokio::test]
async fn deleting_a_public_host_grant_leaves_one_row() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let workflow = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflows (id, tenant_id, name, version, yaml_source, domain_json, temporal_def_json) \
         VALUES ($1, 'aegis-system', 'reaches-out', '1.0.0', 'x', '{}', '{}')",
    )
    .bind(workflow)
    .execute(&db.pool)
    .await
    .expect("a workflow to grant it to");
    sqlx::query(
        "INSERT INTO network_any_public_host_grants (context_name, workflow_id, granted_by) \
         VALUES ('zaru-pro', $1, 'u-granter')",
    )
    .bind(workflow)
    .execute(&db.pool)
    .await
    .expect("a grant to delete");
    let base = serve(
        admin_network_grants_router(AdminNetworkGrantsState {
            store: Some(Arc::new(PostgresAnyPublicHostGrants::new(db.pool.clone()))
                as Arc<dyn AnyPublicHostGrantStore>),
        }),
        Some(identity_provider(&[(
            "admin-token",
            operator(AegisRole::Admin),
            "",
        )])),
        None,
    )
    .await;
    let before = rows(&db.pool).await.len();
    let (status, answer) = send(
        &base,
        &reqwest::Method::DELETE,
        &format!("/v1/admin/network/any-public-host-grants/zaru-pro/{workflow}"),
        &None,
        Some("admin-token"),
    )
    .await;
    assert_eq!(status, 200, "{answer}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 1, "{log:?}");
    let (by, action, on, was, is) = &log[before];
    assert_eq!(by, &operator(AegisRole::Admin).sub);
    assert_eq!(action, "network_any_public_host_grant.delete");
    assert_eq!(
        on,
        &format!("network_any_public_host_grant:zaru-pro/{workflow}")
    );
    assert_eq!(was.as_ref().unwrap()["granted_by"], "u-granter");
    assert_eq!(is, &None);
    db.remove().await;
}

/// Suspending a tenant and opening it again each leave one row with the
/// change; asked again, nothing changes and no row is written. A change whose
/// row cannot be written is not made.
#[tokio::test]
async fn suspending_a_tenant_and_opening_it_again_each_leave_one_row() {
    use aegis_orchestrator_core::domain::repository::TenantRepository;
    use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantStatus};
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::{
        PostgresTenantRepository, SuspensionChange,
    };
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenants = PostgresTenantRepository::new(db.pool.clone());
    let acme = TenantId::new("acme").unwrap();
    tenants
        .insert(&Tenant::new(
            acme.clone(),
            "Acme".into(),
            "tenant-acme".into(),
            "tenant-acme/".into(),
        ))
        .await
        .expect("a tenant to suspend");
    let before = rows(&db.pool).await.len();
    for (reason, expected) in [
        (Some("abuse"), SuspensionChange::Changed),
        (Some("abuse"), SuspensionChange::Unchanged),
        (None, SuspensionChange::Changed),
        (None, SuspensionChange::Unchanged),
    ] {
        let change = tenants.set_suspended(&acme, "op-1", reason).await.unwrap();
        assert_eq!(change, expected, "{reason:?}");
        let held = tenants.find_by_slug(&acme).await.unwrap().unwrap().status;
        assert_eq!(held == TenantStatus::Suspended, reason.is_some());
    }
    let log = rows(&db.pool).await;
    let target = "tenant:acme".to_string();
    assert_eq!(
        log[before..],
        [
            (
                "op-1".to_string(),
                "tenant.suspend".to_string(),
                target.clone(),
                Some(json!({"status": "active"})),
                Some(json!({"status": "suspended", "reason": "abuse"})),
            ),
            (
                "op-1".to_string(),
                "tenant.resume".to_string(),
                target,
                Some(json!({"status": "suspended"})),
                Some(json!({"status": "active"})),
            ),
        ]
    );

    let nobody = TenantId::new("nobody").unwrap();
    assert_eq!(
        tenants
            .set_suspended(&nobody, "op-1", Some("abuse"))
            .await
            .unwrap(),
        SuspensionChange::NoSuchTenant
    );

    sqlx::query("ALTER TABLE admin_audit_log ADD CONSTRAINT no_rows CHECK (false) NOT VALID")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(tenants
        .set_suspended(&acme, "op-1", Some("abuse"))
        .await
        .is_err());
    let held = tenants.find_by_slug(&acme).await.unwrap().unwrap();
    assert!(held.is_active(), "suspended without its row");
    db.remove().await;
}

/// The routes that end an operator's escalations, over the store the daemon
/// uses, and the service beneath them.
async fn escalations(pool: &PgPool) -> (String, Arc<OperatorEscalationService>) {
    let service = Arc::new(OperatorEscalationService::new(
        Arc::new(PostgresOperatorEscalationRepository::new(pool.clone())),
        OperatorEscalationConfig::default(),
    ));
    let web = json!({ "azp": MINTING_CLIENT_ID });
    let base = serve(
        operator_escalations_router(OperatorEscalationsState {
            service: Some(service.clone()),
            api_keys: None,
        }),
        Some(identity_provider_with_claims(&[
            ("admin-token", operator(AegisRole::Admin), "", web.clone()),
            ("operator-token", operator(AegisRole::Operator), "", web),
        ])),
        None,
    )
    .await;
    (base, service)
}

/// An active escalation of the operator behind `operator-token`, on a key of
/// its own.
async fn escalated(service: &OperatorEscalationService) -> OperatorEscalation {
    let minted = service
        .mint(
            &operator(AegisRole::Operator).sub,
            "u-operator",
            AegisRole::Operator,
        )
        .await
        .expect("a code");
    let key = RedeemingKey {
        api_key_id: uuid::Uuid::new_v4(),
        user_id: "u-operator".to_string(),
        has_stored_role: false,
    };
    service
        .redeem(&key, &minted.code)
        .await
        .expect("an escalation")
}

async fn end_for_operator(base: &str) -> (u16, Value) {
    send(
        base,
        &reqwest::Method::POST,
        "/v1/admin/operator-escalations/end-for-operator",
        &Some(json!({ "system_sub": operator(AegisRole::Operator).sub })),
        Some("admin-token"),
    )
    .await
}

/// `row` records that `by` ended `escalation` for `reason`: the escalation as
/// it stood, and as it stands.
fn assert_ended_row(row: &Row, by: &str, escalation: &OperatorEscalation, reason: &str) {
    let (actor, action, on, was, is) = row;
    assert_eq!(
        (actor.as_str(), action.as_str(), on),
        (by, audit_action::ENDED, &escalation.api_key_id.to_string())
    );
    let was = was.as_ref().expect("the escalation before");
    let is = is.as_ref().expect("the escalation after");
    for state in [was, is] {
        assert_eq!(state["escalation_id"], json!(escalation.id));
        assert_eq!(state["operator"], json!(escalation.system_sub));
    }
    assert_eq!(was["aegis_role"], "aegis:operator");
    assert!(was["ended_at"].is_null(), "{was}");
    assert!(was["end_reason"].is_null(), "{was}");
    assert!(is["ended_at"].is_string(), "{is}");
    assert_eq!(is["end_reason"], reason);
}

#[tokio::test]
async fn an_admin_ending_an_operators_escalations_leaves_one_row_each() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (base, service) = escalations(&db.pool).await;
    let held = [escalated(&service).await, escalated(&service).await];
    let before = rows(&db.pool).await.len();
    let (status, answer) = end_for_operator(&base).await;
    assert_eq!((status, &answer["ended"]), (200, &json!(2)), "{answer}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 2, "{log:?}");
    for escalation in &held {
        let row = log[before..]
            .iter()
            .find(|row| row.2 == escalation.api_key_id.to_string())
            .expect("a row of each escalation");
        let admin = operator(AegisRole::Admin).sub;
        assert_ended_row(row, &admin, escalation, "operator_demoted");
    }

    let (status, answer) = end_for_operator(&base).await;
    assert_eq!((status, &answer["ended"]), (200, &json!(0)), "{answer}");
    assert_eq!(
        rows(&db.pool).await.len(),
        before + 2,
        "nothing was left to end"
    );
    db.remove().await;
}

#[tokio::test]
async fn an_operator_ending_their_own_escalation_leaves_one_row() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (base, service) = escalations(&db.pool).await;
    let held = escalated(&service).await;
    let before = rows(&db.pool).await.len();
    let path = format!("/v1/admin/operator-escalations/{}", held.id);
    let end = || async {
        send(
            &base,
            &reqwest::Method::DELETE,
            &path,
            &None,
            Some("operator-token"),
        )
        .await
    };
    let (status, answer) = end().await;
    assert_eq!(status, 200, "{answer}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 1, "{log:?}");
    assert_ended_row(&log[before], &held.system_sub, &held, "operator_web");

    assert_eq!(end().await.0, 404);
    assert_eq!(rows(&db.pool).await.len(), before + 1);
    db.remove().await;
}

/// An end whose row cannot be written is not made, and the answer says so;
/// once rows can be written, the same request ends the escalations and names
/// who did. Meanwhile the escalation gives nothing: a call made under it is
/// refused when its own row cannot be written
/// (`ToolInvocationService::audit_escalated_call`).
#[tokio::test]
async fn an_end_whose_row_cannot_be_written_is_made_by_the_next_try() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (base, service) = escalations(&db.pool).await;
    let held = [escalated(&service).await, escalated(&service).await];
    let before = rows(&db.pool).await.len();
    sqlx::query("ALTER TABLE admin_audit_log ADD CONSTRAINT no_rows CHECK (false) NOT VALID")
        .execute(&db.pool)
        .await
        .unwrap();

    let (status, answer) = end_for_operator(&base).await;
    assert_eq!(
        (status, answer["error"].as_str()),
        (500, Some("not_ended")),
        "{answer}"
    );
    let (status, answer) = send(
        &base,
        &reqwest::Method::DELETE,
        &format!("/v1/admin/operator-escalations/{}", held[0].id),
        &None,
        Some("operator-token"),
    )
    .await;
    assert_eq!(
        (status, answer["error"].as_str()),
        (500, Some("not_ended")),
        "{answer}"
    );
    let active = service
        .list_active_for_operator(&held[0].system_sub)
        .await
        .unwrap();
    assert_eq!(active.len(), 2, "{active:?}");
    assert!(service
        .audit_tool_call(&held[0], "aegis.task.list", "*")
        .await
        .is_err());

    sqlx::query("ALTER TABLE admin_audit_log DROP CONSTRAINT no_rows")
        .execute(&db.pool)
        .await
        .unwrap();
    let (status, answer) = end_for_operator(&base).await;
    assert_eq!((status, &answer["ended"]), (200, &json!(2)), "{answer}");
    let log = rows(&db.pool).await;
    assert_eq!(log.len(), before + 2, "{log:?}");
    let admin = operator(AegisRole::Admin).sub;
    assert!(log[before..].iter().all(|row| row.0 == admin), "{log:?}");
    db.remove().await;
}
