// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL store of the confirmed `read` tools of provider registrations
//! (aegis-architecture ITEM-522; migration 177). Every act and its
//! `admin_audit_log` row are written together.

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::domain::provider_read_confirmation::{
    ReadConfirmation, ReadConfirmationRepository, READS_CONFIRMED_ACTION, READS_ENDED_ACTION,
    READ_CALLED_ACTION,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

const SELECT_COLUMNS: &str = "id, tenant_id, user_sub, registration_id, registration, server, \
                              covers_sha256, approval_id, confirmed_at";

pub struct PgReadConfirmationRepository {
    pool: PgPool,
}

impl PgReadConfirmationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

fn row_to_confirmation(r: &sqlx::postgres::PgRow) -> Result<ReadConfirmation, RepositoryError> {
    let tenant: String = r.get("tenant_id");
    Ok(ReadConfirmation {
        id: r.get("id"),
        tenant_id: TenantId::from_string(&tenant)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        user_sub: r.get("user_sub"),
        registration_id: r.get("registration_id"),
        registration: r.get("registration"),
        server: r.get("server"),
        covers_sha256: r.get("covers_sha256"),
        approval_id: r.get("approval_id"),
        confirmed_at: r.get("confirmed_at"),
    })
}

/// End the standing rows `which` picks and audit each, in one statement. `$1`
/// is who ends them; the condition's own values start at `$3`.
fn end_sql(which: &str) -> String {
    format!(
        "WITH ended AS ( \
             UPDATE provider_read_confirmations SET ended_at = now(), ended_by = $1 \
             WHERE ended_at IS NULL AND {which} \
             RETURNING id, tenant_id, registration, user_sub, server, covers_sha256 \
         ) \
         INSERT INTO admin_audit_log (actor_id, action, target_resource, after_state) \
         SELECT $1, $2, 'provider-registration:' || tenant_id || '/' || registration, \
                jsonb_build_object('confirmation_id', id, 'person', user_sub, \
                                   'server', server, 'covers_sha256', covers_sha256) \
         FROM ended"
    )
}

/// End what `user_sub` confirmed in the team `team_id`'s workspace, on the
/// connection that ends their membership.
pub(super) async fn end_for_member(
    connection: &mut sqlx::PgConnection,
    team_id: Uuid,
    user_sub: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&end_sql(
        "user_sub = $3 AND tenant_id = (SELECT tenant_id FROM teams WHERE id = $4)",
    ))
    .bind("aegis-system:membership-ended")
    .bind(READS_ENDED_ACTION)
    .bind(user_sub)
    .bind(team_id)
    .execute(connection)
    .await?;
    Ok(())
}

#[async_trait]
impl ReadConfirmationRepository for PgReadConfirmationRepository {
    async fn confirm(&self, confirmation: &ReadConfirmation) -> Result<(), RepositoryError> {
        let c = confirmation;
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query(&end_sql("registration_id = $3 AND user_sub = $1"))
            .bind(&c.user_sub)
            .bind(READS_ENDED_ACTION)
            .bind(c.registration_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(&format!(
            "INSERT INTO provider_read_confirmations ({SELECT_COLUMNS}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
        ))
        .bind(c.id)
        .bind(c.tenant_id.as_str())
        .bind(&c.user_sub)
        .bind(c.registration_id)
        .bind(&c.registration)
        .bind(&c.server)
        .bind(&c.covers_sha256)
        .bind(c.approval_id)
        .bind(c.confirmed_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, after_state) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&c.user_sub)
        .bind(READS_CONFIRMED_ACTION)
        .bind(c.audit_target())
        .bind(serde_json::json!({
            "confirmation_id": c.id,
            "person": c.user_sub,
            "server": c.server,
            "covers_sha256": c.covers_sha256,
            "approval_id": c.approval_id,
        }))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn find(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        registration_id: Uuid,
    ) -> Result<Option<ReadConfirmation>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_read_confirmations \
             WHERE tenant_id = $1 AND user_sub = $2 AND registration_id = $3 \
             AND ended_at IS NULL"
        ))
        .bind(tenant.as_str())
        .bind(user_sub)
        .bind(registration_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_confirmation).transpose()
    }

    async fn list_for_user(
        &self,
        tenant: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ReadConfirmation>, RepositoryError> {
        let rows = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_read_confirmations \
             WHERE tenant_id = $1 AND user_sub = $2 AND ended_at IS NULL \
             ORDER BY registration"
        ))
        .bind(tenant.as_str())
        .bind(user_sub)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(row_to_confirmation).collect()
    }

    async fn withdraw(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        id: Uuid,
    ) -> Result<bool, RepositoryError> {
        let done = sqlx::query(&end_sql("user_sub = $1 AND id = $3 AND tenant_id = $4"))
            .bind(user_sub)
            .bind(READS_ENDED_ACTION)
            .bind(id)
            .bind(tenant.as_str())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn end_for_registration(
        &self,
        registration_id: Uuid,
        actor: &str,
    ) -> Result<(), RepositoryError> {
        sqlx::query(&end_sql("registration_id = $3"))
            .bind(actor)
            .bind(READS_ENDED_ACTION)
            .bind(registration_id)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn record_call(
        &self,
        confirmation: &ReadConfirmation,
        tool: &str,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, after_state) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&confirmation.user_sub)
        .bind(READ_CALLED_ACTION)
        .bind(confirmation.audit_target())
        .bind(serde_json::json!({
            "confirmation_id": confirmation.id,
            "person": confirmation.user_sub,
            "server": confirmation.server,
            "tool": tool,
        }))
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }
}
