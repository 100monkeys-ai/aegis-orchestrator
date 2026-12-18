// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL repository for API key management (ADR-093).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

// ── Row Types ────────────────────────────────────────────────────────────────

/// A single row from `api_keys`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyRow {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub key_hash: String,
    pub scopes: Vec<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub status: String,
    pub tenant_id: String,
    pub aegis_role: Option<String>,
    /// The profile chosen for the key (Zaru ADR-0071 D3): the only
    /// connections a call on the key reaches. `None` reaches none.
    pub profile_id: Option<Uuid>,
    /// The tenant a call on the key acts in (migration 073): the owner's
    /// own tenant (`tenant_id`) or a team tenant they are a member of.
    pub workspace_tenant_id: String,
}

/// Data required to insert a new `api_keys` row.
#[derive(Debug)]
pub struct CreateApiKeyRow {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub key_hash: String,
    pub scopes: Vec<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub tenant_id: String,
    pub aegis_role: Option<String>,
    /// The profile chosen at creation, if any (Zaru ADR-0071 D3).
    pub profile_id: Option<Uuid>,
    /// The workspace the key acts in (migration 073).
    pub workspace_tenant_id: String,
}

// ── Repository ───────────────────────────────────────────────────────────────

/// Thin repository over the `api_keys` table.
pub struct PostgresApiKeyRepository {
    pool: PgPool,
}

impl PostgresApiKeyRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Map a [`sqlx::postgres::PgRow`] into an [`ApiKeyRow`].
    fn map_row(row: &sqlx::postgres::PgRow) -> ApiKeyRow {
        ApiKeyRow {
            id: row.get("id"),
            user_id: row.get("user_id"),
            name: row.get("name"),
            key_hash: row.get("key_hash"),
            scopes: row.get("scopes"),
            expires_at: row.get("expires_at"),
            last_used_at: row.get("last_used_at"),
            created_at: row.get("created_at"),
            status: row.get("status"),
            tenant_id: row.get("tenant_id"),
            aegis_role: row.get("aegis_role"),
            profile_id: row.get("profile_id"),
            workspace_tenant_id: row.get("workspace_tenant_id"),
        }
    }

    /// Column list shared by all SELECT queries.
    const SELECT_COLS: &str = "id, user_id, name, key_hash, scopes, expires_at, last_used_at, created_at, status, tenant_id, aegis_role, profile_id, workspace_tenant_id";

    /// List all API keys belonging to `user_id`, newest first.
    pub async fn list_for_user(&self, user_id: &str) -> Result<Vec<ApiKeyRow>, sqlx::Error> {
        let sql = format!(
            "SELECT {} FROM api_keys WHERE user_id = $1 ORDER BY created_at DESC",
            Self::SELECT_COLS
        );
        let rows = sqlx::query(&sql)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;

        Ok(rows.iter().map(Self::map_row).collect())
    }

    /// Find an active, non-expired API key by its SHA-256 hash.
    /// Also bumps `last_used_at` to track usage.
    pub async fn find_by_key_hash(&self, key_hash: &str) -> Result<Option<ApiKeyRow>, sqlx::Error> {
        let sql = format!(
            r#"UPDATE api_keys
               SET last_used_at = NOW()
               WHERE key_hash = $1 AND status = 'active'
                 AND (expires_at IS NULL OR expires_at > NOW())
               RETURNING {}"#,
            Self::SELECT_COLS
        );
        let row = sqlx::query(&sql)
            .bind(key_hash)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row.as_ref().map(Self::map_row))
    }

    /// Insert a new API key row and return the persisted record.
    pub async fn create(&self, row: &CreateApiKeyRow) -> Result<ApiKeyRow, sqlx::Error> {
        let sql = format!(
            r#"INSERT INTO api_keys (id, user_id, name, key_hash, scopes, expires_at, tenant_id, aegis_role, profile_id, workspace_tenant_id)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
               RETURNING {}"#,
            Self::SELECT_COLS
        );
        let result = sqlx::query(&sql)
            .bind(row.id)
            .bind(&row.user_id)
            .bind(&row.name)
            .bind(&row.key_hash)
            .bind(&row.scopes)
            .bind(row.expires_at)
            .bind(&row.tenant_id)
            .bind(&row.aegis_role)
            .bind(row.profile_id)
            .bind(&row.workspace_tenant_id)
            .fetch_one(&self.pool)
            .await?;

        Ok(Self::map_row(&result))
    }

    /// Revoke an API key.  Returns `true` if the key was found and revoked,
    /// `false` if it did not exist or was already revoked.
    pub async fn revoke(&self, id: Uuid, user_id: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE api_keys SET status = 'revoked'
            WHERE id = $1 AND user_id = $2 AND status = 'active'
            "#,
        )
        .bind(id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Set or clear the profile of the owner's active key (Zaru ADR-0071
    /// D3). Returns `true` if the key was found and changed, `false` if it
    /// does not exist, is not `user_id`'s, or is revoked.
    pub async fn set_profile(
        &self,
        id: Uuid,
        user_id: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE api_keys SET profile_id = $3
            WHERE id = $1 AND user_id = $2 AND status = 'active'
            "#,
        )
        .bind(id)
        .bind(user_id)
        .bind(profile_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Rename the owner's active key; `false` when there is no such key.
    pub async fn set_name(&self, id: Uuid, user_id: &str, name: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE api_keys SET name = $3 WHERE id = $1 AND user_id = $2 AND status = 'active'",
        )
        .bind(id)
        .bind(user_id)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Set the workspace and the profile of the owner's active key
    /// together (AEGIS ADR-093's entry of 2026-12-07): a workspace changed
    /// with no profile named clears the profile. Returns `true` if the key
    /// was found and changed, `false` if it does not exist, is not
    /// `user_id`'s, is revoked, or carries a stored role (an operator
    /// key's workspace is fixed).
    pub async fn set_workspace(
        &self,
        id: Uuid,
        user_id: &str,
        workspace_tenant_id: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE api_keys SET workspace_tenant_id = $3, profile_id = $4
            WHERE id = $1 AND user_id = $2 AND status = 'active' AND aegis_role IS NULL
            "#,
        )
        .bind(id)
        .bind(user_id)
        .bind(workspace_tenant_id)
        .bind(profile_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }
}
