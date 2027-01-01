// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Git Repository Binding Repository — ADR-081
//!
//! Production [`GitRepoBindingRepository`] implementation backed by the
//! `git_repo_bindings` table introduced in migration `019_git_repo_bindings.sql`.
//!
//! ## Schema Summary
//!
//! ```sql
//! git_repo_bindings (id, tenant_id, credential_binding_id, repo_url,
//!                    git_ref_type, git_ref_value, sparse_paths, volume_id,
//!                    label, status, status_error, clone_strategy,
//!                    last_cloned_at, last_commit_sha, auto_refresh,
//!                    webhook_secret_ciphertext, webhook_lookup_hash,
//!                    remote_default_branch, created_at, updated_at)
//! ```
//!
//! Audit 002 §4.37.13 — `webhook_secret` (cleartext) was replaced with the
//! `webhook_secret_ciphertext` (OpenBao Transit ciphertext) +
//! `webhook_lookup_hash` (deterministic SHA-256 lookup index) pair via
//! migration 031.

use super::postgres_volume::parse_volume_row;
use super::postgres_volume_mount::work_holding;
use crate::domain::credential::CredentialBindingId;
use crate::domain::git_repo::{
    BindingsOfDeletedVolumes, CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId,
    GitRepoBindingRepository, GitRepoStatus, RemovalStart,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::{TenantId, VolumeId};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::Row;
use uuid::Uuid;

/// Reads the columns of `git_repo_bindings` that [`hydrate_binding`] takes.
macro_rules! git_bindings {
    ($rest:literal) => {
        concat!(
            "SELECT id, tenant_id, credential_binding_id, repo_url, git_ref_type, git_ref_value, ",
            "sparse_paths, volume_id, label, status, status_error, clone_strategy, ",
            "last_cloned_at, last_commit_sha, auto_refresh, webhook_secret_ciphertext, ",
            "webhook_lookup_hash, shallow, ssh_host_keys, note, remote_default_branch, ",
            "created_at, updated_at ",
            "FROM git_repo_bindings ",
            $rest
        )
    };
}
pub(super) use git_bindings;

pub struct PostgresGitRepoBindingRepository {
    pool: PgPool,
}

impl PostgresGitRepoBindingRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

// ============================================================================
// Mapping helpers
// ============================================================================

/// A ref nobody named is a branch whose name is not known yet: an empty one,
/// which no branch has.
fn git_ref_to_db(git_ref: &GitRef) -> (&'static str, &str) {
    match git_ref {
        GitRef::DefaultBranch {} => ("branch", ""),
        GitRef::Branch(name) => ("branch", name.as_str()),
        GitRef::Tag(name) => ("tag", name.as_str()),
        GitRef::Commit(sha) => ("commit", sha.as_str()),
    }
}

fn db_to_git_ref(ref_type: &str, ref_value: &str) -> Result<GitRef, RepositoryError> {
    match ref_type {
        "branch" if ref_value.is_empty() => Ok(GitRef::DefaultBranch {}),
        "branch" => Ok(GitRef::Branch(ref_value.to_string())),
        "tag" => Ok(GitRef::Tag(ref_value.to_string())),
        "commit" => Ok(GitRef::Commit(ref_value.to_string())),
        other => Err(RepositoryError::Serialization(format!(
            "Unknown git_ref_type: {other}"
        ))),
    }
}

/// Encode [`GitRepoStatus`] into a `(status_text, status_error)` pair.
fn status_to_db(status: &GitRepoStatus) -> (&'static str, Option<&str>) {
    match status {
        GitRepoStatus::Pending => ("Pending", None),
        GitRepoStatus::Cloning => ("Cloning", None),
        GitRepoStatus::Ready => ("Ready", None),
        GitRepoStatus::Refreshing => ("Refreshing", None),
        GitRepoStatus::Failed { error } => ("Failed", Some(error.as_str())),
        GitRepoStatus::Deleted => ("Deleted", None),
    }
}

fn db_to_status(
    status_text: &str,
    status_error: Option<String>,
) -> Result<GitRepoStatus, RepositoryError> {
    match status_text {
        "Pending" => Ok(GitRepoStatus::Pending),
        "Cloning" => Ok(GitRepoStatus::Cloning),
        "Ready" => Ok(GitRepoStatus::Ready),
        "Refreshing" => Ok(GitRepoStatus::Refreshing),
        "Failed" => Ok(GitRepoStatus::Failed {
            error: status_error.unwrap_or_default(),
        }),
        "Deleted" => Ok(GitRepoStatus::Deleted),
        other => Err(RepositoryError::Serialization(format!(
            "Unknown git repo status: {other}"
        ))),
    }
}

/// Encode [`CloneStrategy`] into a text value stored in `clone_strategy`.
///
/// For `EphemeralCli { reason }` we prefix with `EphemeralCli:` so the reason
/// is preserved on round-trip without a separate column.
fn clone_strategy_to_db(strategy: &CloneStrategy) -> String {
    match strategy {
        CloneStrategy::Libgit2 => "Libgit2".to_string(),
        CloneStrategy::EphemeralCli { reason } => format!("EphemeralCli:{reason}"),
    }
}

fn db_to_clone_strategy(s: &str) -> Result<CloneStrategy, RepositoryError> {
    if s == "Libgit2" {
        return Ok(CloneStrategy::Libgit2);
    }
    if let Some(reason) = s.strip_prefix("EphemeralCli:") {
        return Ok(CloneStrategy::EphemeralCli {
            reason: reason.to_string(),
        });
    }
    Err(RepositoryError::Serialization(format!(
        "Unknown clone_strategy: {s}"
    )))
}

/// Hydrate a [`GitRepoBinding`] from a `git_repo_bindings` row.
pub(super) fn hydrate_binding(
    row: &sqlx::postgres::PgRow,
) -> Result<GitRepoBinding, RepositoryError> {
    let id: Uuid = row
        .try_get("id")
        .map_err(|e| RepositoryError::Serialization(format!("id: {e}")))?;
    let tenant_id_str: String = row
        .try_get("tenant_id")
        .map_err(|e| RepositoryError::Serialization(format!("tenant_id: {e}")))?;
    let credential_binding_id: Option<Uuid> = row
        .try_get("credential_binding_id")
        .map_err(|e| RepositoryError::Serialization(format!("credential_binding_id: {e}")))?;
    let repo_url: String = row
        .try_get("repo_url")
        .map_err(|e| RepositoryError::Serialization(format!("repo_url: {e}")))?;
    let git_ref_type: String = row
        .try_get("git_ref_type")
        .map_err(|e| RepositoryError::Serialization(format!("git_ref_type: {e}")))?;
    let git_ref_value: String = row
        .try_get("git_ref_value")
        .map_err(|e| RepositoryError::Serialization(format!("git_ref_value: {e}")))?;
    let sparse_paths_json: Option<serde_json::Value> = row
        .try_get("sparse_paths")
        .map_err(|e| RepositoryError::Serialization(format!("sparse_paths: {e}")))?;
    let volume_id: Uuid = row
        .try_get("volume_id")
        .map_err(|e| RepositoryError::Serialization(format!("volume_id: {e}")))?;
    let label: String = row
        .try_get("label")
        .map_err(|e| RepositoryError::Serialization(format!("label: {e}")))?;
    let status_text: String = row
        .try_get("status")
        .map_err(|e| RepositoryError::Serialization(format!("status: {e}")))?;
    let status_error: Option<String> = row
        .try_get("status_error")
        .map_err(|e| RepositoryError::Serialization(format!("status_error: {e}")))?;
    let clone_strategy_text: String = row
        .try_get("clone_strategy")
        .map_err(|e| RepositoryError::Serialization(format!("clone_strategy: {e}")))?;
    let last_cloned_at: Option<DateTime<Utc>> = row
        .try_get("last_cloned_at")
        .map_err(|e| RepositoryError::Serialization(format!("last_cloned_at: {e}")))?;
    let last_commit_sha: Option<String> = row
        .try_get("last_commit_sha")
        .map_err(|e| RepositoryError::Serialization(format!("last_commit_sha: {e}")))?;
    let auto_refresh: bool = row
        .try_get("auto_refresh")
        .map_err(|e| RepositoryError::Serialization(format!("auto_refresh: {e}")))?;
    // Audit 002 §4.37.13 — store the Transit ciphertext + lookup hash
    // pair instead of the cleartext webhook secret.
    let webhook_secret_ciphertext: Option<String> = row
        .try_get("webhook_secret_ciphertext")
        .map_err(|e| RepositoryError::Serialization(format!("webhook_secret_ciphertext: {e}")))?;
    let webhook_lookup_hash: Option<String> = row
        .try_get("webhook_lookup_hash")
        .map_err(|e| RepositoryError::Serialization(format!("webhook_lookup_hash: {e}")))?;
    let shallow: bool = row
        .try_get("shallow")
        .map_err(|e| RepositoryError::Serialization(format!("shallow: {e}")))?;
    let ssh_host_keys_json: serde_json::Value = row
        .try_get("ssh_host_keys")
        .map_err(|e| RepositoryError::Serialization(format!("ssh_host_keys: {e}")))?;
    let ssh_host_keys = serde_json::from_value(ssh_host_keys_json)
        .map_err(|e| RepositoryError::Serialization(format!("ssh_host_keys deser: {e}")))?;
    let note: Option<String> = row
        .try_get("note")
        .map_err(|e| RepositoryError::Serialization(format!("note: {e}")))?;
    let remote_default_branch: Option<String> = row
        .try_get("remote_default_branch")
        .map_err(|e| RepositoryError::Serialization(format!("remote_default_branch: {e}")))?;
    let created_at: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(|e| RepositoryError::Serialization(format!("created_at: {e}")))?;
    let updated_at: DateTime<Utc> = row
        .try_get("updated_at")
        .map_err(|e| RepositoryError::Serialization(format!("updated_at: {e}")))?;

    let tenant_id = TenantId::new(tenant_id_str)
        .map_err(|e| RepositoryError::Serialization(format!("tenant_id: {e}")))?;

    let sparse_paths: Option<Vec<String>> = match sparse_paths_json {
        Some(v) => Some(
            serde_json::from_value(v)
                .map_err(|e| RepositoryError::Serialization(format!("sparse_paths deser: {e}")))?,
        ),
        None => None,
    };

    Ok(GitRepoBinding {
        id: GitRepoBindingId(id),
        tenant_id,
        credential_binding_id: credential_binding_id.map(CredentialBindingId),
        repo_url: crate::domain::secrets::SensitiveUrl::new(repo_url),
        git_ref: db_to_git_ref(&git_ref_type, &git_ref_value)?,
        remote_default_branch,
        sparse_paths,
        volume_id: VolumeId(volume_id),
        label,
        status: db_to_status(&status_text, status_error)?,
        clone_strategy: db_to_clone_strategy(&clone_strategy_text)?,
        last_cloned_at,
        last_commit_sha,
        auto_refresh,
        shallow,
        // Audit 002 §4.37.13 — cleartext is transient, never persisted.
        // Hydrate as None; the application service decrypts the
        // ciphertext on demand at verify time.
        webhook_secret: None,
        webhook_secret_ciphertext,
        webhook_lookup_hash,
        ssh_host_keys,
        note,
        created_at,
        updated_at,
        domain_events: Vec::new(),
    })
}

// ============================================================================
// Repository implementation
// ============================================================================

impl PostgresGitRepoBindingRepository {
    /// Insert `binding` on `conn`, or update its own tenant's row of it.
    async fn upsert(
        conn: &mut PgConnection,
        binding: &GitRepoBinding,
    ) -> Result<(), RepositoryError> {
        let (git_ref_type, git_ref_value) = git_ref_to_db(&binding.git_ref);
        let (status_text, status_error) = status_to_db(&binding.status);
        let clone_strategy_text = clone_strategy_to_db(&binding.clone_strategy);
        let ssh_host_keys_json = serde_json::to_value(&binding.ssh_host_keys)
            .map_err(|e| RepositoryError::Serialization(format!("ssh_host_keys ser: {e}")))?;
        let sparse_paths_json = binding
            .sparse_paths
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| RepositoryError::Serialization(format!("sparse_paths: {e}")))?;

        let saved = sqlx::query(
            r#"
            INSERT INTO git_repo_bindings (
                id, tenant_id, credential_binding_id, repo_url,
                git_ref_type, git_ref_value, sparse_paths, volume_id,
                label, status, status_error, clone_strategy,
                last_cloned_at, last_commit_sha, auto_refresh,
                webhook_secret_ciphertext, webhook_lookup_hash,
                created_at, updated_at, ssh_host_keys, shallow, note,
                remote_default_branch
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23)
            ON CONFLICT (id) DO UPDATE SET
                credential_binding_id      = EXCLUDED.credential_binding_id,
                repo_url                   = EXCLUDED.repo_url,
                git_ref_type               = EXCLUDED.git_ref_type,
                git_ref_value              = EXCLUDED.git_ref_value,
                sparse_paths               = EXCLUDED.sparse_paths,
                volume_id                  = EXCLUDED.volume_id,
                label                      = EXCLUDED.label,
                status                     = EXCLUDED.status,
                status_error               = EXCLUDED.status_error,
                clone_strategy             = EXCLUDED.clone_strategy,
                last_cloned_at             = EXCLUDED.last_cloned_at,
                last_commit_sha            = EXCLUDED.last_commit_sha,
                auto_refresh               = EXCLUDED.auto_refresh,
                webhook_secret_ciphertext  = EXCLUDED.webhook_secret_ciphertext,
                webhook_lookup_hash        = EXCLUDED.webhook_lookup_hash,
                updated_at                 = EXCLUDED.updated_at,
                ssh_host_keys              = EXCLUDED.ssh_host_keys,
                shallow                    = EXCLUDED.shallow,
                note                       = EXCLUDED.note,
                remote_default_branch      = EXCLUDED.remote_default_branch,
                interruptions              = CASE
                    WHEN EXCLUDED.status IN ('Cloning', 'Refreshing')
                        THEN git_repo_bindings.interruptions
                    ELSE 0
                END
            WHERE git_repo_bindings.tenant_id = EXCLUDED.tenant_id
            "#,
        )
        .bind(binding.id.0)
        .bind(binding.tenant_id.as_str())
        .bind(binding.credential_binding_id.map(|id| id.0))
        // Stored as it always was: the column holds the URL's text.
        .bind(binding.repo_url.expose())
        .bind(git_ref_type)
        .bind(git_ref_value)
        .bind(sparse_paths_json)
        .bind(binding.volume_id.0)
        .bind(&binding.label)
        .bind(status_text)
        .bind(status_error)
        .bind(&clone_strategy_text)
        .bind(binding.last_cloned_at)
        .bind(binding.last_commit_sha.as_deref())
        .bind(binding.auto_refresh)
        // Audit 002 §4.37.13 — persist the encrypted/hashed pair.
        .bind(binding.webhook_secret_ciphertext.as_deref())
        .bind(binding.webhook_lookup_hash.as_deref())
        .bind(binding.created_at)
        .bind(binding.updated_at)
        .bind(ssh_host_keys_json)
        .bind(binding.shallow)
        .bind(binding.note.as_deref())
        .bind(binding.remote_default_branch.as_deref())
        .execute(conn)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to save git_repo_binding {}: {e}",
                binding.id
            ))
        })?;
        // Only the saving tenant's own row is updated (ADR-056;
        // aegis-architecture ITEM-476).
        if saved.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "git repository binding {} is not tenant {}'s; nothing was saved",
                binding.id,
                binding.tenant_id.as_str()
            )));
        }

        Ok(())
    }
}

#[async_trait]
impl GitRepoBindingRepository for PostgresGitRepoBindingRepository {
    async fn save(&self, binding: &GitRepoBinding) -> Result<(), RepositoryError> {
        let mut conn = self.pool.acquire().await.map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to save git_repo_binding {}: {e}",
                binding.id
            ))
        })?;
        Self::upsert(&mut conn, binding).await
    }

    async fn update(&self, binding: &GitRepoBinding) -> Result<bool, RepositoryError> {
        let failed = |e: sqlx::Error| {
            RepositoryError::Database(format!(
                "Failed to update git_repo_binding {}: {e}",
                binding.id
            ))
        };
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // The row's lock keeps a removal out until this is stored.
        let there: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM git_repo_bindings WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
        )
        .bind(binding.id.0)
        .bind(binding.tenant_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        if there.is_none() {
            return Ok(false);
        }
        Self::upsert(&mut tx, binding).await?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }

    async fn find_interrupted(
        &self,
        changed_before: DateTime<Utc>,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        let rows = sqlx::query(git_bindings!(
            "WHERE status IN ('Cloning', 'Refreshing') AND updated_at < $1 \
             ORDER BY updated_at"
        ))
        .bind(changed_before)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to list interrupted git_repo_bindings: {e}"))
        })?;
        rows.iter().map(hydrate_binding).collect()
    }

    async fn claim_interrupted(
        &self,
        id: &GitRepoBindingId,
        seen: DateTime<Utc>,
    ) -> Result<Option<u32>, RepositoryError> {
        let row = sqlx::query(
            "UPDATE git_repo_bindings \
             SET interruptions = interruptions + 1, updated_at = now() \
             WHERE id = $1 AND updated_at = $2 AND status IN ('Cloning', 'Refreshing') \
             RETURNING interruptions",
        )
        .bind(id.0)
        .bind(seen)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to claim interrupted git_repo_binding {id}: {e}"
            ))
        })?;
        row.map(|row| {
            row.try_get::<i32, _>("interruptions")
                .map(|n| n.max(0) as u32)
                .map_err(|e| RepositoryError::Serialization(format!("interruptions: {e}")))
        })
        .transpose()
    }

    async fn renew_lease(&self, id: &GitRepoBindingId) -> Result<bool, RepositoryError> {
        let renewed = sqlx::query(
            "UPDATE git_repo_bindings SET updated_at = now() \
             WHERE id = $1 AND status IN ('Cloning', 'Refreshing')",
        )
        .bind(id.0)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to renew the lease of git_repo_binding {id}: {e}"
            ))
        })?;
        Ok(renewed.rows_affected() == 1)
    }

    async fn begin_step(&self, binding: &GitRepoBinding) -> Result<bool, RepositoryError> {
        let (status_text, status_error) = status_to_db(&binding.status);
        let begun = sqlx::query(
            "UPDATE git_repo_bindings SET status = $3, status_error = $4, updated_at = $5 \
             WHERE id = $1 AND tenant_id = $2",
        )
        .bind(binding.id.0)
        .bind(binding.tenant_id.as_str())
        .bind(status_text)
        .bind(status_error)
        .bind(binding.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to begin a step of git_repo_binding {}: {e}",
                binding.id
            ))
        })?;
        Ok(begun.rows_affected() == 1)
    }

    async fn find_by_id(
        &self,
        id: &GitRepoBindingId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        let row = sqlx::query(git_bindings!("WHERE id = $1"))
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!("Failed to find git_repo_binding {id}: {e}"))
            })?;

        match row {
            Some(row) => Ok(Some(hydrate_binding(&row)?)),
            None => Ok(None),
        }
    }

    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        _owner: &str,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        // ADR-081 Phase 1: bindings are tenant-scoped. The `owner` parameter
        // is retained for API symmetry with the credential repository and is
        // matched at the service layer via the authenticated user's tenant.
        let rows = sqlx::query(git_bindings!("WHERE tenant_id = $1 ORDER BY created_at"))
            .bind(tenant_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!(
                    "Failed to list git_repo_bindings for tenant {}: {e}",
                    tenant_id.as_str()
                ))
            })?;

        let mut bindings = Vec::with_capacity(rows.len());
        for row in &rows {
            bindings.push(hydrate_binding(row)?);
        }
        Ok(bindings)
    }

    async fn find_by_volume_id(
        &self,
        volume_id: &VolumeId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        let row = sqlx::query(git_bindings!("WHERE volume_id = $1"))
            .bind(volume_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!(
                    "Failed to find git_repo_binding for volume {volume_id}: {e}"
                ))
            })?;

        match row {
            Some(row) => Ok(Some(hydrate_binding(&row)?)),
            None => Ok(None),
        }
    }

    async fn find_by_webhook_lookup_hash(
        &self,
        hash: &str,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        // Audit 002 §4.37.13 — query by deterministic HMAC hash, never by
        // cleartext secret. The cleartext is no longer stored.
        let row = sqlx::query(git_bindings!("WHERE webhook_lookup_hash = $1"))
            .bind(hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!(
                    "Failed to look up git_repo_binding by webhook_lookup_hash: {e}"
                ))
            })?;

        match row {
            Some(row) => Ok(Some(hydrate_binding(&row)?)),
            None => Ok(None),
        }
    }

    async fn count_by_owner(
        &self,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<u32, RepositoryError> {
        // A binding's owner is its volume's, by the rule its owner's list
        // reads (`PostgresVolumeRepository::find_by_owner`).
        let row = sqlx::query(
            r#"
            SELECT COUNT(*)::BIGINT AS cnt
            FROM git_repo_bindings b
            JOIN volumes v ON v.id = b.volume_id
            WHERE b.tenant_id = $1
              AND v.tenant_id = $1
              AND v.owner_user_id = $2
              AND v.status #>> '{}' NOT IN ('deleting', 'deleted')
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(owner)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to count git_repo_bindings for tenant {}: {e}",
                tenant_id.as_str()
            ))
        })?;

        let count: i64 = row
            .try_get("cnt")
            .map_err(|e| RepositoryError::Serialization(format!("cnt: {e}")))?;
        Ok(count as u32)
    }

    async fn begin_removal(&self, id: &GitRepoBindingId) -> Result<RemovalStart, RepositoryError> {
        let failed = |e: sqlx::Error| {
            RepositoryError::Database(format!(
                "Failed to begin the removal of git_repo_binding {id}: {e}"
            ))
        };
        // An early return drops the transaction, which rolls it back.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // The binding's lock keeps out a clone or refresh, which writes it;
        // the volume's, a new mount of it.
        let row: Option<(String, Option<String>, Uuid, String)> = sqlx::query_as(
            "SELECT b.status, b.status_error, v.id, v.status #>> '{}' \
             FROM git_repo_bindings b \
             JOIN volumes v ON v.id = b.volume_id AND v.tenant_id = b.tenant_id \
             WHERE b.id = $1 \
             FOR NO KEY UPDATE OF b, v",
        )
        .bind(id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let Some((status, status_error, volume, volume_status)) = row else {
            return Ok(RemovalStart::NotThere);
        };
        let status = db_to_status(&status, status_error)?;
        if status.is_git_step() {
            return Ok(RemovalStart::Busy(status));
        }
        if !matches!(volume_status.as_str(), "deleting" | "deleted") {
            if let Some(held) = work_holding(&mut tx, VolumeId(volume)).await? {
                return Ok(RemovalStart::Held(held));
            }
        }
        sqlx::query(
            "UPDATE volumes SET status = '\"deleting\"'::jsonb \
             WHERE id = $1 AND status #>> '{}' NOT IN ('attached', 'deleting', 'deleted')",
        )
        .bind(volume)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(RemovalStart::Begun)
    }

    async fn delete(&self, id: &GitRepoBindingId) -> Result<(), RepositoryError> {
        self.delete_if_there(id).await.map(|_| ())
    }

    async fn delete_if_there(&self, id: &GitRepoBindingId) -> Result<bool, RepositoryError> {
        let failed = |e: sqlx::Error| {
            RepositoryError::Database(format!("Failed to delete git_repo_binding {id}: {e}"))
        };
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // The row's lock keeps out a new session, which references it.
        let label: Option<String> =
            sqlx::query_scalar("SELECT label FROM git_repo_bindings WHERE id = $1 FOR UPDATE")
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?;
        let Some(label) = label else {
            return Ok(false);
        };
        end_sessions_and_delete(&mut tx, id, &label)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }
}

#[async_trait]
impl BindingsOfDeletedVolumes for PostgresGitRepoBindingRepository {
    async fn find(&self, limit: i64) -> Result<Vec<GitRepoBindingId>, RepositoryError> {
        // In no fixed order, so that bindings that cannot be removed do not
        // hold up the ones behind them. One whose volume is another tenant's
        // is among them, for `remove` to refuse with an error.
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT b.id FROM git_repo_bindings b \
             JOIN volumes v ON v.id = b.volume_id \
             WHERE v.status #>> '{}' IN ('deleting', 'deleted') \
               AND b.status NOT IN ('Cloning', 'Refreshing') \
             ORDER BY random() LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to list the git_repo_bindings of deleted volumes: {e}"
            ))
        })?;
        Ok(ids.into_iter().map(GitRepoBindingId).collect())
    }

    async fn remove(&self, id: &GitRepoBindingId) -> Result<Option<VolumeId>, RepositoryError> {
        let failed = |e: sqlx::Error| {
            RepositoryError::Database(format!("Failed to remove git_repo_binding {id}: {e}"))
        };
        // An early return drops the transaction, which rolls it back.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // The volume's row is not deleted, so its lock lets through whoever
        // only refers to it.
        let row = sqlx::query(
            "SELECT b.label, b.tenant_id AS binding_tenant_id, \
                    v.id, v.name, v.tenant_id, v.storage_class, v.backend, \
                    v.size_limit_bytes, v.status, v.ownership, \
                    v.created_at, v.attached_at, v.detached_at, v.expires_at \
             FROM git_repo_bindings b \
             JOIN volumes v ON v.id = b.volume_id \
             WHERE b.id = $1 AND v.status #>> '{}' IN ('deleting', 'deleted') \
               AND b.status NOT IN ('Cloning', 'Refreshing') \
             FOR UPDATE OF b FOR NO KEY UPDATE OF v",
        )
        .bind(id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let label: String = row.try_get("label").map_err(failed)?;
        let tenant: String = row.try_get("binding_tenant_id").map_err(failed)?;
        let volume = parse_volume_row(row)?;
        if volume.tenant_id.as_str() != tenant {
            return Err(RepositoryError::NotFound(format!(
                "volume {} of git_repo_binding {id} is not tenant {tenant}'s",
                volume.id
            )));
        }
        end_sessions_and_delete(&mut tx, id, &label)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(Some(volume.id))
    }
}

/// End the Studio sessions opened on the binding `id`, whose row the caller
/// has locked, and delete it. A session is kept. A `GitLinked` one cannot be
/// read without its binding, so it becomes one on a volume named as the
/// binding was; `Persistent`, because ending it again then deletes nothing.
async fn end_sessions_and_delete(
    conn: &mut sqlx::PgConnection,
    id: &GitRepoBindingId,
    label: &str,
) -> Result<(), sqlx::Error> {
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
    .bind(label)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM git_repo_bindings WHERE id = $1")
        .bind(id.0)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
