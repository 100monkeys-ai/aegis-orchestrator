// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The backfill of a workflow run's security context (AEGIS ADR-169 D2 and
//! its Update of 2026-12-19 on the run's context; migration 104).
//!
//! Migration 104 adds `workflow_executions.security_context_name`. Before
//! the daemon serves anything, this backfills every row written before it
//! by the rule a start records it with
//! ([`crate::application::run_context::run_context`]):
//!
//! - a run a person started gets that person's context, read from the
//!   starter's recorded identity kind; a row from before that kind was
//!   recorded (migration 097) gets its starter's tier context;
//! - a run no person started gets its tenant's own tier context, the
//!   system tenant the system operator's.
//!
//! The column is then set NOT NULL, so no code path reads a run without a
//! context. A row whose context cannot be determined stops the daemon,
//! which names the row: no context is guessed.

use crate::application::person_tier::PersonTiers;
use crate::application::run_context::{run_context, TenantRunContexts};
use crate::domain::iam::{IdentityKind, UserIdentity};
use crate::domain::tenant::TenantId;
use sqlx::{PgPool, Row};

/// The context a run of `tenant_id` started by `starter`, of the identity
/// kind `kind` when one was recorded, is backfilled with.
pub async fn context_for(
    tenant_id: &TenantId,
    starter: Option<&str>,
    kind: Option<IdentityKind>,
    tiers: &dyn PersonTiers,
    tenants: &dyn TenantRunContexts,
) -> Result<String, String> {
    match (starter, kind) {
        (Some(sub), Some(identity_kind)) => {
            let identity = UserIdentity {
                sub: sub.to_string(),
                realm_slug: String::new(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind,
            };
            run_context(tenant_id, Some(&identity), Some(tenants)).await
        }
        (Some(sub), None) if !tenant_id.is_system() => {
            let tier = tiers.tier_of(sub).await.map_err(|e| e.to_string())?;
            Ok(tier.to_security_context_name().to_string())
        }
        _ => run_context(tenant_id, None, Some(tenants)).await,
    }
}

/// Backfill every run with no context, then make the column NOT NULL.
/// Idempotent: a second run finds no row and sets what is already set.
/// Returns the number of rows it wrote.
pub async fn run(
    pool: &PgPool,
    tiers: &dyn PersonTiers,
    tenants: &dyn TenantRunContexts,
) -> anyhow::Result<usize> {
    let rows = sqlx::query(
        "SELECT id, tenant_id, initiating_user_sub, initiating_identity_kind \
         FROM workflow_executions WHERE security_context_name IS NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut written = 0;
    for row in rows {
        let id: uuid::Uuid = row.get("id");
        let tenant: String = row.get("tenant_id");
        let starter: Option<String> = row.get("initiating_user_sub");
        let kind: Option<serde_json::Value> = row.get("initiating_identity_kind");
        let kind = kind
            .map(serde_json::from_value::<IdentityKind>)
            .transpose()
            .map_err(|e| {
                anyhow::anyhow!(
                    "workflow execution {id}: its starter's identity kind cannot be read ({e}), so its security context cannot be determined"
                )
            })?;
        let tenant_id = TenantId::new(tenant.clone()).map_err(|e| {
            anyhow::anyhow!(
                "workflow execution {id}: its tenant {tenant:?} is not a tenant id ({e}), so its security context cannot be determined"
            )
        })?;
        let context = context_for(&tenant_id, starter.as_deref(), kind, tiers, tenants)
            .await
            .map_err(|why| {
                anyhow::anyhow!(
                    "workflow execution {id}: its security context cannot be determined: {why}"
                )
            })?;
        written += sqlx::query(
            "UPDATE workflow_executions SET security_context_name = $2 \
             WHERE id = $1 AND security_context_name IS NULL",
        )
        .bind(id)
        .bind(&context)
        .execute(pool)
        .await?
        .rows_affected() as usize;
    }
    sqlx::query("ALTER TABLE workflow_executions ALTER COLUMN security_context_name SET NOT NULL")
        .execute(pool)
        .await?;
    Ok(written)
}
