// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL repository for MCP clients connected to Zaru by OAuth (Zaru
//! ADR-0088 O6; migration 076), and the CLI's browser sign-ins among them
//! (migration 099, security-audits/018).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// What signed a person in: an OAuth MCP client, one connection per
/// person and client; or the `aegis-cli` browser sign-in, one connection
/// per Keycloak session (security-audits/018).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionKind {
    Mcp,
    Cli,
}

impl ConnectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ConnectionKind::Mcp => "mcp",
            ConnectionKind::Cli => "cli",
        }
    }

    fn parse(raw: &str) -> Self {
        if raw == "cli" {
            ConnectionKind::Cli
        } else {
            ConnectionKind::Mcp
        }
    }
}

/// A single row from `mcp_connections`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpConnectionRow {
    pub id: Uuid,
    /// The person: the token's `sub`.
    pub user_id: String,
    /// The Keycloak realm that signed the person in.
    pub realm: String,
    /// The client: the token's `azp`.
    pub client_id: String,
    pub client_name: String,
    pub kind: ConnectionKind,
    /// What the connection is for, in its person's words; never blank.
    pub note: String,
    /// A CLI connection's Keycloak session (`sid`); `None` for an MCP one.
    pub session_id: Option<String>,
    /// The tenant a call on an MCP connection acts in: the person's own, or
    /// a team tenant they are an active member of. `None` for a CLI
    /// connection, whose calls act where each names.
    pub workspace_tenant_id: Option<String>,
    /// The profile chosen for the connection; `None` reaches none of the
    /// person's connections.
    pub profile_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    /// When its person saw the notice that it signed in.
    pub noticed_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// Thin repository over `mcp_connections` and `mcp_registered_clients`.
pub struct PostgresMcpConnectionRepository {
    pool: PgPool,
}

const COLUMNS: &str = "id, user_id, realm, client_id, client_name, kind, note, session_id, \
                       workspace_tenant_id, profile_id, created_at, last_used_at, noticed_at, \
                       revoked_at";

impl PostgresMcpConnectionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn map_row(row: &sqlx::postgres::PgRow) -> McpConnectionRow {
        McpConnectionRow {
            id: row.get("id"),
            user_id: row.get("user_id"),
            realm: row.get("realm"),
            client_id: row.get("client_id"),
            client_name: row.get("client_name"),
            kind: ConnectionKind::parse(row.get::<String, _>("kind").as_str()),
            note: row.get("note"),
            session_id: row.get("session_id"),
            workspace_tenant_id: row.get("workspace_tenant_id"),
            profile_id: row.get("profile_id"),
            created_at: row.get("created_at"),
            last_used_at: row.get("last_used_at"),
            noticed_at: row.get("noticed_at"),
            revoked_at: row.get("revoked_at"),
        }
    }

    /// Every connection of `user_id`, revoked ones included, newest first.
    pub async fn list_for_user(&self, user_id: &str) -> Result<Vec<McpConnectionRow>, sqlx::Error> {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM mcp_connections WHERE user_id = $1 ORDER BY created_at DESC"
        ))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(Self::map_row).collect())
    }

    /// The newest MCP connection of `user_id` through `client_id`, revoked
    /// or not.
    pub async fn latest(
        &self,
        user_id: &str,
        client_id: &str,
    ) -> Result<Option<McpConnectionRow>, sqlx::Error> {
        let row = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM mcp_connections WHERE user_id = $1 AND client_id = $2 \
             AND kind = 'mcp' ORDER BY created_at DESC LIMIT 1"
        ))
        .bind(user_id)
        .bind(client_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(Self::map_row))
    }

    /// Record the MCP connection `row` as a new active connection; when one
    /// is already active for its person and client (a concurrent first
    /// call), that one.
    pub async fn record(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, sqlx::Error> {
        let inserted = sqlx::query(&format!(
            "INSERT INTO mcp_connections (id, user_id, realm, client_id, client_name, kind, note, \
             workspace_tenant_id, profile_id, created_at) \
             VALUES ($1, $2, $3, $4, $5, 'mcp', $6, $7, $8, $9) \
             ON CONFLICT (user_id, client_id) WHERE revoked_at IS NULL AND kind = 'mcp' \
             DO NOTHING RETURNING {COLUMNS}"
        ))
        .bind(row.id)
        .bind(&row.user_id)
        .bind(&row.realm)
        .bind(&row.client_id)
        .bind(&row.client_name)
        .bind(&row.note)
        .bind(&row.workspace_tenant_id)
        .bind(row.profile_id)
        .bind(row.created_at)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(inserted) = inserted {
            return Ok(Self::map_row(&inserted));
        }
        let held = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM mcp_connections WHERE user_id = $1 AND client_id = $2 \
             AND kind = 'mcp' AND revoked_at IS NULL"
        ))
        .bind(&row.user_id)
        .bind(&row.client_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(Self::map_row(&held))
    }

    /// Record the CLI connection `row`, kept by its Keycloak session: a
    /// session already recorded and active keeps its connection and takes
    /// `row`'s note.
    pub async fn record_cli_session(
        &self,
        row: &McpConnectionRow,
    ) -> Result<McpConnectionRow, sqlx::Error> {
        let recorded = sqlx::query(&format!(
            "INSERT INTO mcp_connections (id, user_id, realm, client_id, client_name, kind, note, \
             session_id, created_at, last_used_at) \
             VALUES ($1, $2, $3, $4, $5, 'cli', $6, $7, $8, $8) \
             ON CONFLICT (session_id) WHERE revoked_at IS NULL AND kind = 'cli' \
             DO UPDATE SET note = EXCLUDED.note, last_used_at = EXCLUDED.last_used_at \
             WHERE mcp_connections.user_id = EXCLUDED.user_id \
             RETURNING {COLUMNS}"
        ))
        .bind(row.id)
        .bind(&row.user_id)
        .bind(&row.realm)
        .bind(&row.client_id)
        .bind(&row.client_name)
        .bind(&row.note)
        .bind(&row.session_id)
        .bind(row.created_at)
        .fetch_optional(&self.pool)
        .await?;
        recorded
            .as_ref()
            .map(Self::map_row)
            .ok_or(sqlx::Error::RowNotFound)
    }

    /// Whether the CLI connection of the Keycloak session `session_id` was
    /// revoked: its newest row is. A session never recorded is not.
    pub async fn cli_session_revoked(&self, session_id: &str) -> Result<bool, sqlx::Error> {
        let row = sqlx::query(
            "SELECT revoked_at IS NOT NULL AS revoked FROM mcp_connections \
             WHERE kind = 'cli' AND session_id = $1 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some_and(|row| row.get::<bool, _>("revoked")))
    }

    /// Set the note of `user_id`'s active connection `id`; `None` when there
    /// is no such connection.
    pub async fn set_note(
        &self,
        id: Uuid,
        user_id: &str,
        note: &str,
    ) -> Result<Option<McpConnectionRow>, sqlx::Error> {
        let row = sqlx::query(&format!(
            "UPDATE mcp_connections SET note = $3 \
             WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING {COLUMNS}"
        ))
        .bind(id)
        .bind(user_id)
        .bind(note)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(Self::map_row))
    }

    /// Record that `user_id` saw the notice of their active connection `id`
    /// signing in, keeping the first time; `None` when there is no such
    /// connection.
    pub async fn mark_noticed(
        &self,
        id: Uuid,
        user_id: &str,
    ) -> Result<Option<McpConnectionRow>, sqlx::Error> {
        let row = sqlx::query(&format!(
            "UPDATE mcp_connections SET noticed_at = COALESCE(noticed_at, NOW()) \
             WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING {COLUMNS}"
        ))
        .bind(id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(Self::map_row))
    }

    /// Note a call on the connection.
    pub async fn touch(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE mcp_connections SET last_used_at = NOW() WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Set the workspace and profile of `user_id`'s active connection `id`;
    /// `false` when there is no such connection.
    pub async fn set_choice(
        &self,
        id: Uuid,
        user_id: &str,
        workspace: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, sqlx::Error> {
        let done = sqlx::query(
            "UPDATE mcp_connections SET workspace_tenant_id = $3, profile_id = $4 \
             WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
        )
        .bind(id)
        .bind(user_id)
        .bind(workspace)
        .bind(profile_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Revoke `user_id`'s active connection `id`, answering it as revoked;
    /// `None` when there is no such connection.
    pub async fn revoke(
        &self,
        id: Uuid,
        user_id: &str,
    ) -> Result<Option<McpConnectionRow>, sqlx::Error> {
        let row = sqlx::query(&format!(
            "UPDATE mcp_connections SET revoked_at = NOW() \
             WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING {COLUMNS}"
        ))
        .bind(id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(Self::map_row))
    }

    /// Whether any active connection is through `client_id`.
    pub async fn client_in_use(&self, client_id: &str) -> Result<bool, sqlx::Error> {
        let row = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM mcp_connections WHERE client_id = $1 \
             AND revoked_at IS NULL) AS used",
        )
        .bind(client_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.get("used"))
    }

    /// When `client_id` of `realm` was first seen, recording now when never.
    pub async fn first_seen(
        &self,
        realm: &str,
        client_id: &str,
    ) -> Result<DateTime<Utc>, sqlx::Error> {
        let row = sqlx::query(
            "INSERT INTO mcp_registered_clients (realm, client_id) VALUES ($1, $2) \
             ON CONFLICT (realm, client_id) DO UPDATE SET realm = EXCLUDED.realm \
             RETURNING first_seen_at",
        )
        .bind(realm)
        .bind(client_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.get("first_seen_at"))
    }

    /// Forget a purged client.
    pub async fn forget_client(&self, realm: &str, client_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM mcp_registered_clients WHERE realm = $1 AND client_id = $2")
            .bind(realm)
            .bind(client_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
