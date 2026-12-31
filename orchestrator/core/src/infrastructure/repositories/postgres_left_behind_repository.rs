// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL store of the repositories left behind in a team's workspace
//!
//! Production [`LeftBehindStore`] over `git_repo_bindings` and the tables
//! that say whether one is used: `git_repo_run_holds`, `executions`,
//! `workflow_executions` and `canvas_sessions`.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use uuid::Uuid;

use super::postgres_git_repo::hydrate_binding;
use super::postgres_volume_mount::work_holding;
use crate::domain::git_repo::{GitRepoBinding, GitRepoBindingId};
use crate::domain::left_behind_repository::{LeftBehindStore, Removal, REMOVED_ACTION};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::{TenantId, VolumeId};
use crate::domain::team::TeamId;

/// Whether anything uses the binding $1 of the workspace $2: a run that
/// holds it, a run on record that names it in its input ($3, as JSONB
/// containment; it may have begun before holds were recorded), or a Studio
/// session that has not ended and is not known to be $5's. A hold whose run is
/// not on record counts for $4 seconds.
const IN_USE_SQL: &str = r#"
    SELECT EXISTS (
        SELECT 1
        FROM git_repo_run_holds h
        LEFT JOIN executions e ON e.id = h.run_id
        LEFT JOIN workflow_executions w ON w.id = h.run_id
        WHERE h.binding_id = $1
          AND CASE
              WHEN e.id IS NULL AND w.id IS NULL
                  THEN h.held_at > now() - make_interval(secs => $4)
              ELSE COALESCE(w.status, e.status) IN ('pending', 'running')
          END
    ) OR EXISTS (
        SELECT 1
        FROM executions
        WHERE tenant_id = $2
          AND status IN ('pending', 'running')
          AND (input #> '{input,repositories}') @> $3
    ) OR EXISTS (
        SELECT 1
        FROM workflow_executions
        WHERE tenant_id = $2
          AND status IN ('pending', 'running')
          AND (input_params -> 'repositories') @> $3
    ) OR EXISTS (
        SELECT 1
        FROM canvas_sessions
        WHERE git_binding_id = $1
          AND status <> 'Terminated'
          AND person IS DISTINCT FROM $5
    )
"#;

pub struct PostgresLeftBehindStore {
    pool: PgPool,
}

impl PostgresLeftBehindStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db(error: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(error.to_string())
}

#[async_trait]
impl LeftBehindStore for PostgresLeftBehindStore {
    async fn find_by_tenant(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        let rows =
            sqlx::query("SELECT * FROM git_repo_bindings WHERE tenant_id = $1 ORDER BY created_at")
                .bind(tenant.as_str())
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        rows.iter().map(hydrate_binding).collect()
    }

    async fn record_hold(
        &self,
        run: Uuid,
        held: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError> {
        let held: Vec<Uuid> = held.iter().map(|id| id.0).collect();
        let mut tx = self.pool.begin().await.map_err(db)?;
        // The bindings before their holds, as a removal takes them.
        sqlx::query(
            "SELECT id FROM git_repo_bindings WHERE id = ANY($1) ORDER BY id FOR KEY SHARE",
        )
        .bind(&held)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // Holds of runs that have ended say nothing any more.
        sqlx::query(
            "DELETE FROM git_repo_run_holds h \
             WHERE h.binding_id = ANY($1) AND h.run_id <> $2 \
               AND (EXISTS (SELECT 1 FROM executions e WHERE e.id = h.run_id \
                            AND e.status NOT IN ('pending', 'running')) \
                 OR EXISTS (SELECT 1 FROM workflow_executions w WHERE w.id = h.run_id \
                            AND w.status NOT IN ('pending', 'running')))",
        )
        .bind(&held)
        .bind(run)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // The reference to the binding waits for a removal under way, and
        // fails when that removed it.
        sqlx::query(
            "INSERT INTO git_repo_run_holds (binding_id, run_id) \
             SELECT id, $2 FROM unnest($1::uuid[]) AS id ORDER BY id \
             ON CONFLICT (binding_id, run_id) DO UPDATE SET held_at = now()",
        )
        .bind(&held)
        .bind(run)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn drop_holds(
        &self,
        run: Uuid,
        ids: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError> {
        let ids: Vec<Uuid> = ids.iter().map(|id| id.0).collect();
        sqlx::query("DELETE FROM git_repo_run_holds WHERE run_id = $1 AND binding_id = ANY($2)")
            .bind(run)
            .bind(&ids)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn remove(
        &self,
        id: &GitRepoBindingId,
        tenant: &TenantId,
        team: &TeamId,
        owner: &str,
        manager: &str,
        unrecorded_hold: Duration,
    ) -> Result<Removal, RepositoryError> {
        // An early return drops the transaction, which rolls it back.
        let mut tx = self.pool.begin().await.map_err(db)?;

        // The team's row keeps a new membership out until this has ended,
        // the membership's own row a change of it.
        let of_tenant: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM teams WHERE id = $1 AND tenant_id = $2 FOR UPDATE")
                .bind(team.0)
                .bind(tenant.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if of_tenant.is_none() {
            return Ok(Removal::NotThere);
        }
        let role: Option<String> = sqlx::query_scalar(
            "SELECT role FROM team_memberships \
             WHERE team_id = $1 AND user_id = $2 AND status = 'active' FOR SHARE",
        )
        .bind(team.0)
        .bind(manager)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if !matches!(role.as_deref(), Some("owner" | "admin")) {
            return Ok(Removal::NotManager);
        }
        let membership: Option<String> = sqlx::query_scalar(
            "SELECT status FROM team_memberships \
             WHERE team_id = $1 AND user_id = $2 FOR UPDATE",
        )
        .bind(team.0)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if membership.as_deref() == Some("active") {
            return Ok(Removal::NotThere);
        }

        // The binding's row keeps out a new hold and a new Studio session,
        // which reference it, and a clone or refresh, which writes it. The
        // volume's keeps out a change of it, not a reference to it.
        let binding: Option<(String, String, Uuid, String)> = sqlx::query_as(
            "SELECT b.status, b.label, v.id, v.status #>> '{}' \
             FROM git_repo_bindings b \
             JOIN volumes v ON v.id = b.volume_id \
             WHERE b.id = $1 AND b.tenant_id = $2 AND v.owner_user_id = $3 \
             FOR UPDATE OF b FOR NO KEY UPDATE OF v",
        )
        .bind(id.0)
        .bind(tenant.as_str())
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some((status, label, volume, volume_status)) = binding else {
            return Ok(Removal::NotThere);
        };
        if matches!(status.as_str(), "Cloning" | "Refreshing") || volume_status == "attached" {
            return Ok(Removal::InUse);
        }
        let in_use: bool = sqlx::query_scalar(IN_USE_SQL)
            .bind(id.0)
            .bind(tenant.as_str())
            .bind(serde_json::json!([{ "binding_id": id.0 }]))
            .bind(unrecorded_hold.as_secs_f64())
            .bind(owner)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if in_use {
            return Ok(Removal::InUse);
        }
        // Files that are deleted already, or are being deleted, stay so.
        let volume_goes = !matches!(volume_status.as_str(), "deleting" | "deleted");
        if volume_goes && work_holding(&mut tx, VolumeId(volume)).await?.is_some() {
            return Ok(Removal::InUse);
        }

        // The sessions still open are `owner`'s, who is refused in the team's
        // workspace and cannot end them: they end here. An ended session is
        // kept. A `GitLinked` one cannot be read without its binding, so it
        // becomes one on a volume named as the repository was; `Persistent`,
        // because ending it again then deletes nothing.
        sqlx::query(
            "UPDATE canvas_sessions \
             SET last_active_at = CASE WHEN status = 'Terminated' \
                                       THEN last_active_at ELSE now() END, \
                 status = 'Terminated', \
                 git_binding_id = NULL, workspace_mode_kind = 'Persistent', \
                 workspace_mode_label = $2 \
             WHERE git_binding_id = $1",
        )
        .bind(id.0)
        .bind(&label)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query("DELETE FROM git_repo_bindings WHERE id = $1")
            .bind(id.0)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if volume_goes {
            sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
                .bind(volume)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        // Its address is left out: it can hold a secret.
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(manager)
        .bind(REMOVED_ACTION)
        .bind(format!("git-repository:{id}"))
        .bind(serde_json::json!({
            "tenant_id": tenant.as_str(),
            "label": label,
            "added_by": owner,
            "volume_id": volume,
        }))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Removal::Removed)
    }
}
