// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A session's call reads its tenant's registry status, through the real
//! `ToolInvocationService` (AEGIS ADR-073 §6): a suspended tenant's call is
//! refused 403 `TENANT_SUSPENDED`, and the session goes on once the tenant is
//! active again. An operator's session is not read.

use super::approval_gate_tests::{harness, security_context, Harness, USER};
use super::*;
use crate::application::tenant_standing::TenantStandings;
use crate::domain::execution::ExecutionId;
use crate::domain::iam::{AegisRole, IdentityKind};
use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::seal_session::SealSession;
use crate::domain::tenancy::{Tenant, TenantStatus, TENANT_SUSPENDED_MESSAGE};
use serde_json::json;
use std::sync::Mutex as StdMutex;

/// A registry in which every tenant has the status it holds; `None`: it
/// cannot be read.
struct Registry(StdMutex<Option<TenantStatus>>);

#[async_trait::async_trait]
impl TenantRepository for Registry {
    async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError> {
        let Some(status) = self.0.lock().unwrap().clone() else {
            return Err(RepositoryError::Database("unreachable".into()));
        };
        let name = slug.as_str().to_string();
        let mut tenant = Tenant::new(slug.clone(), name.clone(), name.clone(), name);
        tenant.status = status;
        Ok(Some(tenant))
    }
    async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
        unimplemented!("not read here")
    }
    async fn insert(&self, _: &Tenant) -> Result<(), RepositoryError> {
        unimplemented!("not written here")
    }
    async fn update_status(&self, _: &TenantId, _: &TenantStatus) -> Result<(), RepositoryError> {
        unimplemented!("not written here")
    }
}

async fn reading(status: Option<TenantStatus>) -> (Harness, Arc<Registry>) {
    let h = harness().await;
    let registry = Arc::new(Registry(StdMutex::new(status)));
    h.service
        .set_tenant_standings(TenantStandings::new(registry.clone(), Arc::default()));
    (h, registry)
}

/// One call of a new session of `kind` in the harness's tenant.
async fn call(h: &Harness, kind: Option<IdentityKind>) -> Result<Value, SealSessionError> {
    let token = format!("token-{}", uuid::Uuid::new_v4());
    let session = SealSession::new(
        h.agent_id,
        ExecutionId::new(),
        vec![],
        token.clone(),
        security_context("aegis.*"),
        h.tenant.clone(),
    )
    .with_principal_metadata(Some(USER.to_string()), Some(USER.to_string()), None, None)
    .with_caller_identity_kind(kind);
    h.sessions.save(session).await.unwrap();
    h.route_tool(&token, "aegis.agent.list", json!({}), None)
        .await
}

fn code(answer: &Result<Value, SealSessionError>) -> Option<&'static str> {
    answer.as_ref().err().map(|e| e.refusal().code)
}

#[tokio::test]
async fn a_call_in_a_suspended_tenant_is_refused_403_until_it_is_active() {
    let (h, registry) = reading(Some(TenantStatus::Suspended)).await;
    let answer = call(&h, None).await;
    let Err(refused) = &answer else {
        panic!("the call ran: {answer:?}");
    };
    let refusal = refused.refusal();
    assert_eq!(
        (refusal.http_status, refusal.code),
        (403, "TENANT_SUSPENDED"),
        "{refusal:?}"
    );
    assert_eq!(refusal.message, TENANT_SUSPENDED_MESSAGE);

    *registry.0.lock().unwrap() = Some(TenantStatus::Active);
    let answer = call(&h, None).await;
    assert_ne!(code(&answer), Some("TENANT_SUSPENDED"), "{answer:?}");
}

#[tokio::test]
async fn a_call_in_a_deleted_tenant_is_refused_403() {
    let (h, _) = reading(Some(TenantStatus::Deleted)).await;
    let refusal = call(&h, None).await.unwrap_err().refusal();
    assert_eq!(
        (refusal.http_status, refusal.code),
        (403, "TENANT_DELETED"),
        "{refusal:?}"
    );
}

#[tokio::test]
async fn a_status_that_cannot_be_read_refuses_the_call_as_the_platforms_fault() {
    let (h, _) = reading(None).await;
    let refusal = call(&h, None).await.unwrap_err().refusal();
    assert_eq!((refusal.http_status, refusal.internal), (500, true));
}

/// Operators are who opens a suspended tenant again.
#[tokio::test]
async fn an_operators_session_is_not_read() {
    let (h, _) = reading(Some(TenantStatus::Suspended)).await;
    let operator = IdentityKind::Operator {
        aegis_role: AegisRole::Operator,
    };
    let answer = call(&h, Some(operator)).await;
    assert_ne!(code(&answer), Some("TENANT_SUSPENDED"), "{answer:?}");
}
