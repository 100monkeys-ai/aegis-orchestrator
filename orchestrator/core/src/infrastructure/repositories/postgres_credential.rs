// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Credential Binding Repository — ADR-025, ADR-078
//!
//! Production [`CredentialBindingRepository`] implementation backed by the
//! `credential_bindings`, `credential_grants`, and `oauth_pending_states` tables
//! introduced in migration `011_credential_bindings.sql`.
//!
//! ## Schema Summary
//!
//! ```sql
//! credential_bindings (id, owner_user_id, tenant_id, credential_type, provider,
//!                      label, secret_path, scope, scope_team_id, status,
//!                      oauth_scopes, external_account_id, service_url, tags,
//!                      created_at, updated_at, mailbox_settings, reach,
//!                      calendar_settings, credential_template,
//!                      secret_replaced_at, app_settings)
//! credential_grants    (id, binding_id, target_type, target_value, granted_at, granted_by)
//! oauth_pending_states (state, binding_id, pkce_verifier, redirect_uri, created_at)
//! ```

use crate::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialGrantId,
    CredentialMetadata, CredentialProvider, CredentialScope, CredentialStatus, CredentialType,
    GrantTarget, MoveAnswer, MoveRight, Named, NamedBy, OAuthPendingState, UserCredentialBinding,
};
use crate::domain::own_mcp::OwnServerName;
use crate::domain::secrets::SecretPath;
use crate::domain::shared_kernel::{AgentId, TenantId};
use crate::domain::team::MembershipRole;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::Row;
use uuid::Uuid;

/// Reads the columns of `credential_bindings` that [`hydrate_binding`] takes.
macro_rules! bindings {
    ($rest:literal) => {
        concat!(
            "SELECT id, owner_user_id, tenant_id, credential_type, provider, label, secret_path, ",
            "scope, scope_team_id, status, oauth_scopes, external_account_id, service_url, tags, ",
            "mailbox_settings, reach, calendar_settings, credential_template, ",
            "secret_replaced_at, app_settings, created_at, updated_at FROM credential_bindings ",
            $rest
        )
    };
}

pub struct PostgresCredentialBindingRepository {
    pool: PgPool,
}

impl PostgresCredentialBindingRepository {
    /// Attaches to each of `bindings` its grants, in the order they were
    /// granted, in one statement for all of them: from a member every
    /// statement is a WAN round trip (AEGIS ADR-152). None when `bindings`
    /// is empty.
    async fn attach_grants(&self, bindings: &mut [UserCredentialBinding]) -> anyhow::Result<()> {
        if bindings.is_empty() {
            return Ok(());
        }
        let ids: Vec<Uuid> = bindings.iter().map(|b| b.id.0).collect();
        let rows = sqlx::query(
            "SELECT id, binding_id, target_type, target_value, granted_at, granted_by \
             FROM credential_grants WHERE binding_id = ANY($1) ORDER BY granted_at",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to load grants for {} bindings: {e}", ids.len()))?;
        let mut by_binding: std::collections::HashMap<Uuid, Vec<CredentialGrant>> =
            std::collections::HashMap::new();
        for row in &rows {
            let grant = hydrate_grant(row)?;
            by_binding
                .entry(grant.binding_id.0)
                .or_default()
                .push(grant);
        }
        for binding in bindings {
            binding.grants = by_binding.remove(&binding.id.0).unwrap_or_default();
        }
        Ok(())
    }

    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Every binding whose provider is a former server name, its provider
    /// rewritten to the server's own name (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 6; the rule is
    /// [`former_names_migration::provider`](super::former_names_migration::provider)).
    /// Only a row still naming a former name is read, and it is written only
    /// while it still does, so a second run rewrites nothing.
    pub async fn rewrite_former_names(
        &self,
        former: &crate::domain::node_config::FormerNames,
    ) -> Result<
        super::former_names_migration::TableRewrite,
        crate::domain::repository::RepositoryError,
    > {
        let rows =
            sqlx::query("SELECT id, provider FROM credential_bindings WHERE provider = ANY($1)")
                .bind(former.formers())
                .fetch_all(&self.pool)
                .await?;
        let mut done = super::former_names_migration::TableRewrite::default();
        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let stored: String = row.try_get("provider")?;
            let Some(provider) = super::former_names_migration::provider(former, &stored) else {
                continue;
            };
            let written = sqlx::query(
                "UPDATE credential_bindings SET provider = $2 WHERE id = $1 AND provider = $3",
            )
            .bind(id)
            .bind(&provider)
            .bind(&stored)
            .execute(&self.pool)
            .await?;
            done.rewritten += written.rows_affected();
        }
        Ok(done)
    }
}

// ============================================================================
// Mapping helpers
// ============================================================================

/// A scope as the columns `scope` and `scope_team_id` hold it.
fn scope_to_db(scope: &CredentialScope) -> (&'static str, Option<Uuid>) {
    match scope {
        CredentialScope::Personal => ("personal", None),
        CredentialScope::Team { team_id } => ("team", Some(*team_id)),
        CredentialScope::Tenant => ("tenant", None),
    }
}

fn credential_type_to_str(ct: &CredentialType) -> &'static str {
    match ct {
        CredentialType::Secret => "secret",
        CredentialType::OAuth2 => "oauth2",
        CredentialType::Variable => "variable",
        CredentialType::ServiceAccount => "service_account",
        CredentialType::Mailbox => "mailbox",
        CredentialType::Calendar => "calendar",
        CredentialType::App => "app",
    }
}

fn str_to_credential_type(s: &str) -> anyhow::Result<CredentialType> {
    match s {
        "secret" => Ok(CredentialType::Secret),
        "oauth2" => Ok(CredentialType::OAuth2),
        "variable" => Ok(CredentialType::Variable),
        "service_account" => Ok(CredentialType::ServiceAccount),
        "mailbox" => Ok(CredentialType::Mailbox),
        "calendar" => Ok(CredentialType::Calendar),
        "app" => Ok(CredentialType::App),
        other => Err(anyhow::anyhow!("Unknown credential_type: {other}")),
    }
}

/// The prefix the code before AEGIS ADR-125's Update of 2026-10-04 wrote
/// before a provider it did not enumerate (`custom:stripe`). Such rows exist
/// and are read, never written again.
const LEGACY_CUSTOM_PREFIX: &str = "custom:";

/// A provider is stored as its name, as given (ADR-125, Update of
/// 2026-10-04, clause 1).
fn provider_to_str(p: &CredentialProvider) -> String {
    p.as_str().to_string()
}

/// A stored provider reads back as the string it is, a row of a provider no
/// registry serves any more included; a row written as `custom:<name>` reads as `<name>`, the name
/// its user gave.
fn str_to_provider(s: &str) -> CredentialProvider {
    CredentialProvider::new(s.strip_prefix(LEGACY_CUSTOM_PREFIX).unwrap_or(s))
}

fn status_to_str(s: &CredentialStatus) -> &'static str {
    match s {
        CredentialStatus::Active => "active",
        CredentialStatus::Revoked => "revoked",
        CredentialStatus::Expired => "expired",
        CredentialStatus::PendingOAuth => "pending_oauth",
        CredentialStatus::PendingMigration => "pending_migration",
    }
}

fn str_to_status(s: &str) -> anyhow::Result<CredentialStatus> {
    match s {
        "active" => Ok(CredentialStatus::Active),
        "revoked" => Ok(CredentialStatus::Revoked),
        "expired" => Ok(CredentialStatus::Expired),
        "pending_oauth" => Ok(CredentialStatus::PendingOAuth),
        "pending_migration" => Ok(CredentialStatus::PendingMigration),
        other => Err(anyhow::anyhow!("Unknown credential status: {other}")),
    }
}

/// Encode a [`GrantTarget`] into a `(target_type, target_value)` pair stored
/// in the `credential_grants` table.
fn grant_target_to_db(target: &GrantTarget) -> (String, String) {
    match target {
        GrantTarget::Agent { agent_id } => ("agent".to_string(), agent_id.0.to_string()),
        GrantTarget::Workflow { workflow_id } => ("workflow".to_string(), workflow_id.to_string()),
        GrantTarget::AllAgents => ("all_agents".to_string(), "".to_string()),
    }
}

fn db_to_grant_target(target_type: &str, target_value: &str) -> anyhow::Result<GrantTarget> {
    match target_type {
        "agent" => {
            let uuid = Uuid::parse_str(target_value)
                .map_err(|e| anyhow::anyhow!("Invalid agent_id UUID in grant: {e}"))?;
            Ok(GrantTarget::Agent {
                agent_id: AgentId(uuid),
            })
        }
        "workflow" => {
            let uuid = Uuid::parse_str(target_value)
                .map_err(|e| anyhow::anyhow!("Invalid workflow_id UUID in grant: {e}"))?;
            Ok(GrantTarget::Workflow { workflow_id: uuid })
        }
        "all_agents" => Ok(GrantTarget::AllAgents),
        other => Err(anyhow::anyhow!("Unknown grant target_type: {other}")),
    }
}

// ============================================================================
// Row hydration
// ============================================================================

/// Hydrate a [`UserCredentialBinding`] from a flat `credential_bindings` row.
///
/// Grants must be loaded separately and appended by the caller.
fn hydrate_binding(row: &sqlx::postgres::PgRow) -> anyhow::Result<UserCredentialBinding> {
    let id: Uuid = row.try_get("id")?;
    let owner_user_id: String = row.try_get("owner_user_id")?;
    let tenant_id_str: String = row.try_get("tenant_id")?;
    let credential_type_str: String = row.try_get("credential_type")?;
    let provider_str: String = row.try_get("provider")?;
    let label: String = row.try_get("label")?;
    let secret_path_str: String = row.try_get("secret_path")?;
    let scope_str: String = row.try_get("scope")?;
    let scope_team_id: Option<Uuid> = row.try_get("scope_team_id")?;
    let status_str: String = row.try_get("status")?;
    let oauth_scopes: Option<Vec<String>> = row.try_get("oauth_scopes")?;
    let external_account_id: Option<String> = row.try_get("external_account_id")?;
    let service_url: Option<String> = row.try_get("service_url")?;
    let tags: Option<serde_json::Value> = row.try_get("tags")?;
    // Migration 035 (AEGIS ADR-125 D1); NULL for every non-mailbox row.
    let mailbox_settings: Option<serde_json::Value> = row.try_get("mailbox_settings")?;
    let mailbox = mailbox_settings
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| anyhow::anyhow!("Invalid mailbox_settings for binding {id}: {e}"))?;
    // Migration 042 (AEGIS ADR-132 (7a) S2); NULL for every binding whose
    // provider is not a remote server.
    let reach_json: Option<serde_json::Value> = row.try_get("reach")?;
    let reach = reach_json
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| anyhow::anyhow!("Invalid reach for binding {id}: {e}"))?;
    // Migration 047 (AEGIS ADR-138 K4); NULL for every binding that is not a
    // calendar account.
    let calendar_settings: Option<serde_json::Value> = row.try_get("calendar_settings")?;
    let calendar = calendar_settings
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| anyhow::anyhow!("Invalid calendar_settings for binding {id}: {e}"))?;
    let credential_template_json: Option<serde_json::Value> = row.try_get("credential_template")?;
    let credential_template = credential_template_json
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| anyhow::anyhow!("Invalid credential_template for binding {id}: {e}"))?;
    // Migration 178 (AEGIS DEC-137 c10); NULL until a secret is replaced.
    let secret_replaced_at: Option<DateTime<Utc>> = row.try_get("secret_replaced_at")?;
    // Migration 180; NULL for every binding that holds no App's key.
    let app_settings: Option<serde_json::Value> = row.try_get("app_settings")?;
    let app = app_settings
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| anyhow::anyhow!("Invalid app_settings for binding {id}: {e}"))?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;

    let tenant_id = TenantId::new(tenant_id_str).map_err(|e| anyhow::anyhow!(e))?;
    let credential_type = str_to_credential_type(&credential_type_str)?;
    let provider = str_to_provider(&provider_str);
    let status = str_to_status(&status_str)?;

    // Reconstruct SecretPath from the stored canonical string.
    // The stored value is the `full_path()` output: namespace/mount_point/path.
    // We store it as a simple opaque string and reconstruct using `new("","","<path>")`.
    // The effective_mount is recomputed at use-time from the tenant_id on the binding.
    let secret_path = SecretPath::for_tenant(tenant_id.clone(), "kv", secret_path_str);

    let scope = match scope_str.as_str() {
        "team" => {
            let team_id = scope_team_id
                .ok_or_else(|| anyhow::anyhow!("scope='team' but scope_team_id is NULL"))?;
            CredentialScope::Team { team_id }
        }
        "tenant" => CredentialScope::Tenant,
        _ => CredentialScope::Personal,
    };

    Ok(UserCredentialBinding {
        id: CredentialBindingId(id),
        owner_user_id,
        tenant_id,
        credential_type,
        provider,
        secret_path,
        scope,
        status,
        metadata: CredentialMetadata {
            label,
            tags,
            service_url,
            external_account_id,
            oauth_scopes,
            mailbox,
            reach,
            calendar,
            credential_template,
            secret_replaced_at,
            app,
        },
        grants: Vec::new(),
        created_at,
        updated_at,
    })
}

/// Hydrate a [`CredentialGrant`] from a `credential_grants` row.
fn hydrate_grant(row: &sqlx::postgres::PgRow) -> anyhow::Result<CredentialGrant> {
    let id: Uuid = row.try_get("id")?;
    let binding_id: Uuid = row.try_get("binding_id")?;
    let target_type: String = row.try_get("target_type")?;
    let target_value: String = row.try_get("target_value")?;
    let granted_at: DateTime<Utc> = row.try_get("granted_at")?;
    let granted_by: String = row.try_get("granted_by")?;

    let target = db_to_grant_target(&target_type, &target_value)?;

    Ok(CredentialGrant {
        id: CredentialGrantId(id),
        binding_id: CredentialBindingId(binding_id),
        target,
        granted_at,
        granted_by,
    })
}

/// `value` as the JSON column `column` holds it.
fn to_json<T: serde::Serialize>(
    column: &str,
    value: Option<&T>,
) -> anyhow::Result<Option<serde_json::Value>> {
    value
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| anyhow::anyhow!("Failed to encode {column}: {e}"))
}

/// Replace the stored grants of `binding` by the ones it has.
async fn replace_grants(
    conn: &mut PgConnection,
    binding: &UserCredentialBinding,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM credential_grants WHERE binding_id = $1")
        .bind(binding.id.0)
        .execute(&mut *conn)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to delete grants for binding {}: {e}", binding.id))?;
    for grant in &binding.grants {
        let (target_type, target_value) = grant_target_to_db(&grant.target);
        sqlx::query(
            r#"
            INSERT INTO credential_grants (id, binding_id, target_type, target_value, granted_at, granted_by)
            VALUES ($1, $2, $3, $4, $5, $6)
            "#,
        )
        .bind(grant.id.0)
        .bind(binding.id.0)
        .bind(&target_type)
        .bind(&target_value)
        .bind(grant.granted_at)
        .bind(&grant.granted_by)
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to insert grant {} for binding {}: {e}",
                grant.id,
                binding.id
            )
        })?;
    }
    Ok(())
}

/// Whether `right` holds, its rows locked until the caller's transaction
/// ends: a team that is being suspended, or a role that is being taken away,
/// waits for the move or is seen by it.
async fn right_stands(conn: &mut PgConnection, right: &MoveRight) -> Result<bool, sqlx::Error> {
    if right.teams.is_empty() {
        return Ok(true);
    }
    let active = sqlx::query(
        "SELECT id FROM teams WHERE id = ANY($1) AND status = 'active' ORDER BY id FOR SHARE",
    )
    .bind(&right.teams)
    .fetch_all(&mut *conn)
    .await?;
    if active.len() != right.teams.len() {
        return Ok(false);
    }
    let Some(person) = &right.manager else {
        return Ok(true);
    };
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT role FROM team_memberships \
         WHERE team_id = ANY($1) AND user_id = $2 AND status = 'active' \
         ORDER BY team_id FOR SHARE",
    )
    .bind(&right.teams)
    .bind(person)
    .fetch_all(&mut *conn)
    .await?;
    Ok(roles.len() == right.teams.len()
        && roles.iter().all(|role| {
            role.parse::<MembershipRole>()
                .is_ok_and(|role| role.can_manage_membership())
        }))
}

/// Every binding, in any tenant, whose provider ends with `suffix`, without
/// its grants.
async fn with_provider_suffix(
    conn: &mut PgConnection,
    suffix: &str,
) -> anyhow::Result<Vec<UserCredentialBinding>> {
    // The suffix is a separator and hex (never `%` or `_`), so it is
    // matched literally.
    let rows = sqlx::query(bindings!(
        "WHERE right(provider, char_length($1)) = $1 \
         ORDER BY created_at"
    ))
    .bind(suffix)
    .fetch_all(conn)
    .await
    .map_err(|e| anyhow::anyhow!("Failed to list bindings by provider suffix: {e}"))?;
    rows.iter().map(hydrate_binding).collect()
}

/// Hold `name` to the servers that are stored, in the caller's transaction,
/// and keep every other taker of a name in its scope waiting until that
/// transaction ends. The lock is taken in a statement of its own, so the
/// servers are read as the last holder left them.
async fn hold_name(conn: &mut PgConnection, name: &OwnServerName) -> anyhow::Result<()> {
    let suffix = name.suffix();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("aegis.own_server_name:{suffix}"))
        .execute(&mut *conn)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to lock the own servers' names: {e}"))?;
    name.check(&with_provider_suffix(conn, &suffix).await?)?;
    Ok(())
}

impl PostgresCredentialBindingRepository {
    /// Insert `binding`, or write over its tenant's own row of that id, with
    /// its grants.
    async fn write_binding(
        conn: &mut PgConnection,
        binding: &UserCredentialBinding,
    ) -> anyhow::Result<()> {
        let (scope_str, scope_team_id) = scope_to_db(&binding.scope);
        let mailbox_settings: Option<serde_json::Value> = binding
            .metadata
            .mailbox
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode mailbox_settings: {e}"))?;
        let reach: Option<serde_json::Value> = binding
            .metadata
            .reach
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode reach: {e}"))?;
        let calendar_settings: Option<serde_json::Value> = binding
            .metadata
            .calendar
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode calendar_settings: {e}"))?;
        let credential_template: Option<serde_json::Value> = binding
            .metadata
            .credential_template
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode credential_template: {e}"))?;
        let app_settings: Option<serde_json::Value> = binding
            .metadata
            .app
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode app_settings: {e}"))?;

        let saved = sqlx::query(
            r#"
            INSERT INTO credential_bindings (
                id, owner_user_id, tenant_id, credential_type, provider,
                label, secret_path, scope, scope_team_id, status,
                oauth_scopes, external_account_id, service_url, tags,
                created_at, updated_at, mailbox_settings, reach, calendar_settings,
                credential_template, secret_replaced_at, app_settings
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22)
            ON CONFLICT (id) DO UPDATE SET
                owner_user_id       = EXCLUDED.owner_user_id,
                credential_type     = EXCLUDED.credential_type,
                provider            = EXCLUDED.provider,
                label               = EXCLUDED.label,
                secret_path         = EXCLUDED.secret_path,
                scope               = EXCLUDED.scope,
                scope_team_id       = EXCLUDED.scope_team_id,
                status              = EXCLUDED.status,
                oauth_scopes        = EXCLUDED.oauth_scopes,
                external_account_id = EXCLUDED.external_account_id,
                service_url         = EXCLUDED.service_url,
                tags                = EXCLUDED.tags,
                updated_at          = EXCLUDED.updated_at,
                mailbox_settings    = EXCLUDED.mailbox_settings,
                reach               = EXCLUDED.reach,
                calendar_settings   = EXCLUDED.calendar_settings,
                credential_template = EXCLUDED.credential_template,
                -- A save of an older copy never takes a replacement back:
                -- app_settings of a stored row change in update alone.
                secret_replaced_at  = GREATEST(credential_bindings.secret_replaced_at, EXCLUDED.secret_replaced_at)
            WHERE credential_bindings.tenant_id = EXCLUDED.tenant_id
            "#,
        )
        .bind(binding.id.0)
        .bind(&binding.owner_user_id)
        .bind(binding.tenant_id.as_str())
        .bind(credential_type_to_str(&binding.credential_type))
        .bind(provider_to_str(&binding.provider))
        .bind(&binding.metadata.label)
        .bind(binding.secret_path.path())
        .bind(scope_str)
        .bind(scope_team_id)
        .bind(status_to_str(&binding.status))
        .bind(binding.metadata.oauth_scopes.as_deref())
        .bind(binding.metadata.external_account_id.as_deref())
        .bind(binding.metadata.service_url.as_deref())
        .bind(&binding.metadata.tags)
        .bind(binding.created_at)
        .bind(binding.updated_at)
        .bind(&mailbox_settings)
        .bind(&reach)
        .bind(&calendar_settings)
        .bind(&credential_template)
        .bind(binding.metadata.secret_replaced_at)
        .bind(&app_settings)
        .execute(&mut *conn)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to save credential binding {}: {e}", binding.id))?;
        // Only the saving tenant's own row is updated (ADR-056;
        // aegis-architecture ITEM-476); its grants are left too.
        anyhow::ensure!(
            saved.rows_affected() > 0,
            "credential binding {} is not tenant {}'s; nothing was saved",
            binding.id,
            binding.tenant_id.as_str()
        );

        replace_grants(conn, binding).await
    }

    /// Write the new `binding` and take back the delete that was owed at its
    /// secret path before the secret was written, in the caller's transaction.
    async fn write_new(
        conn: &mut PgConnection,
        binding: &UserCredentialBinding,
    ) -> anyhow::Result<()> {
        Self::write_binding(conn, binding).await?;
        anyhow::ensure!(
            take_secret(conn, binding).await?,
            "the secret of the new credential binding {} is not held for it any more; nothing was stored",
            binding.id
        );
        Ok(())
    }

    /// Store `changed` over its row as it was read, in the caller's
    /// transaction, which is to be committed only on [`MoveAnswer::Moved`].
    async fn write_change(
        conn: &mut PgConnection,
        changed: &UserCredentialBinding,
        as_read: DateTime<Utc>,
        right: &MoveRight,
    ) -> anyhow::Result<MoveAnswer> {
        let id = changed.id;
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to update credential binding {id}: {e}");
        let (scope, scope_team_id) = scope_to_db(&changed.scope);
        let metadata = &changed.metadata;
        let mailbox_settings = to_json("mailbox_settings", metadata.mailbox.as_ref())?;
        let reach = to_json("reach", metadata.reach.as_ref())?;
        let calendar_settings = to_json("calendar_settings", metadata.calendar.as_ref())?;
        let app_settings = to_json("app_settings", metadata.app.as_ref())?;
        let credential_template =
            to_json("credential_template", metadata.credential_template.as_ref())?;

        if !right_stands(conn, right).await.map_err(failed)? {
            return Ok(MoveAnswer::RightEnded);
        }
        if let Some(name) = &right.name {
            hold_name(conn, name).await?;
        }
        let row = sqlx::query(
            r#"
            UPDATE credential_bindings SET
                credential_type     = $4,
                provider            = $5,
                label               = $6,
                secret_path         = $7,
                scope               = $8,
                scope_team_id       = $9,
                status              = $10,
                oauth_scopes        = $11,
                external_account_id = $12,
                service_url         = $13,
                tags                = $14,
                updated_at          = $15,
                mailbox_settings    = $16,
                reach               = $17,
                calendar_settings   = $18,
                credential_template = $19,
                secret_replaced_at  = GREATEST(credential_bindings.secret_replaced_at, $20),
                app_settings        = $21
            WHERE id = $1 AND tenant_id = $2 AND updated_at = $3
            "#,
        )
        .bind(id.0)
        .bind(changed.tenant_id.as_str())
        .bind(as_read)
        .bind(credential_type_to_str(&changed.credential_type))
        .bind(provider_to_str(&changed.provider))
        .bind(&metadata.label)
        .bind(changed.secret_path.path())
        .bind(scope)
        .bind(scope_team_id)
        .bind(status_to_str(&changed.status))
        .bind(metadata.oauth_scopes.as_deref())
        .bind(metadata.external_account_id.as_deref())
        .bind(metadata.service_url.as_deref())
        .bind(&metadata.tags)
        .bind(changed.updated_at)
        .bind(&mailbox_settings)
        .bind(&reach)
        .bind(&calendar_settings)
        .bind(&credential_template)
        .bind(metadata.secret_replaced_at)
        .bind(&app_settings)
        .execute(&mut *conn)
        .await
        .map_err(failed)?;
        if row.rows_affected() != 1 {
            return Ok(MoveAnswer::Changed);
        }
        replace_grants(conn, changed).await?;
        Ok(MoveAnswer::Moved)
    }
}

/// Take back the delete owed at `binding`'s secret path, in the transaction
/// that stores the row naming it. `false` when none is owed or a drain has
/// begun it: the secret may then be gone.
async fn take_secret(
    conn: &mut PgConnection,
    binding: &UserCredentialBinding,
) -> anyhow::Result<bool> {
    let at = &binding.secret_path;
    super::postgres_vault_delete_queue::take_back(conn, &at.effective_mount(), at.path())
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to keep the secret of credential binding {}: {e}",
                binding.id
            )
        })
}

/// Delete what `user_id` kept for themselves alone in the workspace of the
/// team `team_id`, on the connection that ends their membership, and owe each
/// secret's delete there (Zaru ADR-0085 S10; migration 077). What is shared
/// with the team stays, as does what lies in any other workspace. How many
/// went.
pub(super) async fn end_for_member(
    conn: &mut PgConnection,
    team_id: Uuid,
    user_id: &str,
) -> Result<u64, sqlx::Error> {
    let gone = sqlx::query(
        "DELETE FROM credential_bindings b USING teams t \
         WHERE t.id = $1 AND b.tenant_id = t.tenant_id \
           AND b.owner_user_id = $2 AND b.scope = $3 \
         RETURNING b.tenant_id, b.secret_path",
    )
    .bind(team_id)
    .bind(user_id)
    .bind(scope_to_db(&CredentialScope::Personal).0)
    .fetch_all(&mut *conn)
    .await?;
    for row in &gone {
        let tenant: String = row.try_get("tenant_id")?;
        let path: String = row.try_get("secret_path")?;
        let tenant = TenantId::from_string(&tenant)
            .map_err(|e| sqlx::Error::Decode(format!("tenant {tenant}: {e}").into()))?;
        let at = SecretPath::for_tenant(tenant, "kv", path);
        super::postgres_vault_delete_queue::enqueue_late(
            &mut *conn,
            &at.effective_mount(),
            at.path(),
            false,
        )
        .await?;
    }
    Ok(gone.len() as u64)
}

// ============================================================================
// Repository implementation
// ============================================================================

#[async_trait]
impl CredentialBindingRepository for PostgresCredentialBindingRepository {
    // -----------------------------------------------------------------------
    // save
    // -----------------------------------------------------------------------

    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        let mut conn = self.pool.acquire().await.map_err(|e| {
            anyhow::anyhow!("Failed to save credential binding {}: {e}", binding.id)
        })?;
        Self::write_binding(&mut conn, binding).await
    }

    // -----------------------------------------------------------------------
    // a new secret and its row (aegis-architecture ITEM-690)
    // -----------------------------------------------------------------------

    async fn prepare_secret(&self, at: &SecretPath, due: DateTime<Utc>) -> anyhow::Result<bool> {
        let failed = |e: sqlx::Error| anyhow::anyhow!("Failed to prepare a new secret: {e}");
        let mut conn = self.pool.acquire().await.map_err(failed)?;
        super::postgres_vault_delete_queue::enqueue_from(
            &mut conn,
            &at.effective_mount(),
            at.path(),
            due,
        )
        .await
        .map_err(failed)
    }

    async fn add(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        let id = binding.id;
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to add the new credential binding {id}: {e}");
        // A transaction that is not committed below is rolled back on drop.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        Self::write_new(&mut tx, binding).await?;
        tx.commit().await.map_err(failed)
    }

    async fn prepare_connection(
        &self,
        pending: &UserCredentialBinding,
        at: &SecretPath,
        due: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        // The same look at the row, and the same delete, as before a move.
        self.prepare_move(pending, at, due).await
    }

    async fn connect(
        &self,
        connected: &UserCredentialBinding,
        as_read: DateTime<Utc>,
    ) -> anyhow::Result<MoveAnswer> {
        let id = connected.id;
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to connect credential binding {id}: {e}");
        let no_right = MoveRight {
            manager: None,
            teams: Vec::new(),
            name: None,
        };
        // A transaction that is not committed below is rolled back on drop.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let answer = Self::write_change(&mut tx, connected, as_read, &no_right).await?;
        if answer != MoveAnswer::Moved {
            return Ok(answer);
        }
        if !take_secret(&mut tx, connected).await? {
            return Ok(MoveAnswer::Changed);
        }
        tx.commit().await.map_err(failed)?;
        Ok(MoveAnswer::Moved)
    }

    async fn add_own_server(
        &self,
        binding: &UserCredentialBinding,
        name: &OwnServerName,
    ) -> anyhow::Result<()> {
        let id = binding.id;
        let failed = |e: sqlx::Error| anyhow::anyhow!("Failed to add own server {id}: {e}");
        // A transaction that is not committed below is rolled back on drop.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        hold_name(&mut tx, name).await?;
        Self::write_new(&mut tx, binding).await?;
        tx.commit().await.map_err(failed)
    }

    // -----------------------------------------------------------------------
    // find_by_id
    // -----------------------------------------------------------------------

    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let row = sqlx::query(bindings!("WHERE id = $1"))
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to find credential binding {}: {e}", id))?;

        let Some(row) = row else {
            return Ok(None);
        };

        let mut binding = [hydrate_binding(&row)?];
        self.attach_grants(&mut binding).await?;
        let [binding] = binding;
        Ok(Some(binding))
    }

    async fn find_by_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let rows = sqlx::query(bindings!(
            "WHERE tenant_id = $1 \
             ORDER BY created_at"
        ))
        .bind(tenant_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to list credential bindings for tenant {}: {e}",
                tenant_id.as_str()
            )
        })?;
        let mut bindings = rows
            .iter()
            .map(hydrate_binding)
            .collect::<anyhow::Result<Vec<_>>>()?;
        self.attach_grants(&mut bindings).await?;
        Ok(bindings)
    }

    async fn find_by_team_scope(&self, team: Uuid) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let rows = sqlx::query(bindings!(
            "WHERE scope = 'team' AND scope_team_id = $1 \
             ORDER BY created_at"
        ))
        .bind(team)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to list the bindings shared with team {team}: {e}"))?;
        rows.iter().map(hydrate_binding).collect()
    }

    async fn find_by_provider_suffix(
        &self,
        suffix: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list bindings by provider suffix: {e}"))?;
        with_provider_suffix(&mut conn, suffix).await
    }

    // -----------------------------------------------------------------------
    // find_by_owner
    // -----------------------------------------------------------------------

    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let rows = sqlx::query(bindings!(
            "WHERE tenant_id = $1 AND owner_user_id = $2 \
             ORDER BY created_at"
        ))
        .bind(tenant_id.as_str())
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to list credential bindings for tenant {} / user {}: {e}",
                tenant_id.as_str(),
                owner_user_id
            )
        })?;

        let mut bindings = rows
            .iter()
            .map(hydrate_binding)
            .collect::<anyhow::Result<Vec<_>>>()?;
        self.attach_grants(&mut bindings).await?;
        Ok(bindings)
    }

    // -----------------------------------------------------------------------
    // find_active_grants_for_target
    // -----------------------------------------------------------------------

    async fn find_active_grants_for_target(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
        provider: &CredentialProvider,
        target: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        let (target_type, target_value) = grant_target_to_db(target);
        // A row written as `custom:<name>` before ADR-125's Update of
        // 2026-10-04 answers its name too (the query's `'custom:' || $3`).
        let provider_str = provider_to_str(provider);

        let rows = sqlx::query(
            r#"
            SELECT g.id, g.binding_id, g.target_type, g.target_value, g.granted_at, g.granted_by
            FROM credential_grants g
            JOIN credential_bindings b ON b.id = g.binding_id
            WHERE b.tenant_id    = $1
              AND b.owner_user_id = $2
              AND b.provider IN ($3, 'custom:' || $3)
              AND b.status        = 'active'
              AND g.target_type   = $4
              AND g.target_value  = $5
            ORDER BY g.granted_at
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(owner_user_id)
        .bind(&provider_str)
        .bind(&target_type)
        .bind(&target_value)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to query active grants: {e}"))?;

        let mut grants = Vec::with_capacity(rows.len());
        for row in &rows {
            grants.push(hydrate_grant(row)?);
        }

        Ok(grants)
    }

    // -----------------------------------------------------------------------
    // delete
    // -----------------------------------------------------------------------

    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        // credential_grants rows cascade-delete via ON DELETE CASCADE. The
        // binding's secret is owed in the same transaction (migration 077):
        // the row is never gone while its secret is not. A replacement of the
        // secret can be under way, so its path is looked at again.
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to delete credential binding {id}: {e}");
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let gone = sqlx::query(
            "DELETE FROM credential_bindings WHERE id = $1 RETURNING tenant_id, secret_path",
        )
        .bind(id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        if let Some(row) = gone {
            let tenant: String = row.try_get("tenant_id").map_err(failed)?;
            let path: String = row.try_get("secret_path").map_err(failed)?;
            let tenant = TenantId::from_string(&tenant)
                .map_err(|e| anyhow::anyhow!("credential binding {id} has tenant {tenant}: {e}"))?;
            let at = SecretPath::for_tenant(tenant, "kv", path);
            let mount = at.effective_mount();
            super::postgres_vault_delete_queue::enqueue_late(&mut tx, &mount, at.path(), false)
                .await
                .map_err(failed)?;
        }
        tx.commit().await.map_err(failed)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // update (aegis-architecture ITEM-588)
    // -----------------------------------------------------------------------

    async fn update(
        &self,
        changed: &UserCredentialBinding,
        as_read: DateTime<Utc>,
        right: &MoveRight,
    ) -> anyhow::Result<MoveAnswer> {
        let id = changed.id;
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to update credential binding {id}: {e}");
        // A transaction that is not committed below is rolled back on drop.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let answer = Self::write_change(&mut tx, changed, as_read, right).await?;
        if answer == MoveAnswer::Moved {
            tx.commit().await.map_err(failed)?;
        }
        Ok(answer)
    }

    // -----------------------------------------------------------------------
    // move to another tenant (aegis-architecture ITEM-588)
    // -----------------------------------------------------------------------

    async fn prepare_move(
        &self,
        from: &UserCredentialBinding,
        to: &SecretPath,
        due: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let id = from.id;
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to prepare the move of binding {id}: {e}");
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // Locked, so a move that is being committed is seen: its new path is
        // this one, and a delete owed there would take a secret in use.
        let as_read = sqlx::query(
            "SELECT id FROM credential_bindings \
             WHERE id = $1 AND tenant_id = $2 AND updated_at = $3 FOR UPDATE",
        )
        .bind(id.0)
        .bind(from.tenant_id.as_str())
        .bind(from.updated_at)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        if as_read.is_none() {
            return Ok(false);
        }
        let owed = super::postgres_vault_delete_queue::enqueue_from(
            &mut tx,
            &to.effective_mount(),
            to.path(),
            due,
        )
        .await
        .map_err(failed)?;
        if owed {
            tx.commit().await.map_err(failed)?;
        }
        Ok(owed)
    }

    async fn move_binding(
        &self,
        from: &UserCredentialBinding,
        moved: &UserCredentialBinding,
        right: &MoveRight,
    ) -> anyhow::Result<MoveAnswer> {
        let id = from.id;
        let failed =
            |e: sqlx::Error| anyhow::anyhow!("Failed to move credential binding {id}: {e}");
        anyhow::ensure!(
            moved.id == id,
            "credential binding {id} cannot be moved to the id {}",
            moved.id
        );
        let (scope, scope_team_id) = scope_to_db(&moved.scope);
        let reach = moved
            .metadata
            .reach
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode reach: {e}"))?;
        let credential_template = moved
            .metadata
            .credential_template
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| anyhow::anyhow!("Failed to encode credential_template: {e}"))?;

        // A transaction that is not committed below is rolled back on drop.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        if !right_stands(&mut tx, right).await.map_err(failed)? {
            return Ok(MoveAnswer::RightEnded);
        }
        if let Some(name) = &right.name {
            hold_name(&mut tx, name).await?;
        }
        let row = sqlx::query(
            r#"
            UPDATE credential_bindings SET
                tenant_id           = $4,
                secret_path         = $5,
                scope               = $6,
                scope_team_id       = $7,
                provider            = $8,
                label               = $9,
                service_url         = $10,
                reach               = $11,
                credential_template = $12,
                updated_at          = $13
            WHERE id = $1 AND tenant_id = $2 AND updated_at = $3
            "#,
        )
        .bind(id.0)
        .bind(from.tenant_id.as_str())
        .bind(from.updated_at)
        .bind(moved.tenant_id.as_str())
        .bind(moved.secret_path.path())
        .bind(scope)
        .bind(scope_team_id)
        .bind(provider_to_str(&moved.provider))
        .bind(&moved.metadata.label)
        .bind(moved.metadata.service_url.as_deref())
        .bind(&reach)
        .bind(&credential_template)
        .bind(moved.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if row.rows_affected() != 1 {
            return Ok(MoveAnswer::Changed);
        }
        let to = &moved.secret_path;
        let kept = super::postgres_vault_delete_queue::take_back(
            &mut tx,
            &to.effective_mount(),
            to.path(),
        )
        .await
        .map_err(failed)?;
        if !kept {
            return Ok(MoveAnswer::Changed);
        }
        super::postgres_vault_delete_queue::enqueue_late(
            &mut tx,
            &from.secret_path.effective_mount(),
            from.secret_path.path(),
            false,
        )
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(MoveAnswer::Moved)
    }

    async fn named_by(&self, binding: &UserCredentialBinding) -> anyhow::Result<NamedBy> {
        let id = binding.id;
        let failed = |e: sqlx::Error| {
            anyhow::anyhow!("Failed to read what names credential binding {id}: {e}")
        };
        let named = |rows: Vec<(Uuid, String)>| -> Vec<Named> {
            rows.into_iter()
                .map(|(id, name)| Named { id, name })
                .collect()
        };
        let tenant = binding.tenant_id.as_str();
        let profiles = sqlx::query_as(
            "SELECT p.id, p.name FROM profiles p \
             JOIN profile_bindings b ON b.profile_id = p.id \
             WHERE p.tenant_id = $1 AND p.user_sub = $2 AND b.binding_id = $3 \
             AND p.deleted_at IS NULL ORDER BY p.name, p.id",
        )
        .bind(tenant)
        .bind(&binding.owner_user_id)
        .bind(id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(failed)?;
        let repositories = sqlx::query_as(
            "SELECT id, label FROM git_repo_bindings \
             WHERE tenant_id = $1 AND credential_binding_id = $2 AND status <> 'Deleted' \
             ORDER BY label, id",
        )
        .bind(tenant)
        .bind(id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(failed)?;
        // `contexts` maps a server to the binding chosen for it, or to null.
        let schedules = sqlx::query_as(
            "SELECT s.id, s.name FROM schedules s \
             WHERE s.tenant_id = $1 AND s.owner_sub = $2 AND s.deleted_at IS NULL \
             AND s.state <> 'completed' AND EXISTS ( \
                 SELECT 1 FROM jsonb_each_text( \
                     CASE WHEN jsonb_typeof(s.contexts) = 'object' \
                          THEN s.contexts ELSE '{}'::jsonb END) AS chosen \
                 WHERE lower(chosen.value) = $3) \
             ORDER BY s.name, s.id",
        )
        .bind(tenant)
        .bind(&binding.owner_user_id)
        .bind(id.0.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(failed)?;
        Ok(NamedBy {
            profiles: named(profiles),
            repositories: named(repositories),
            schedules: named(schedules),
        })
    }

    async fn any_team_suspended(&self, teams: &[Uuid]) -> anyhow::Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM teams WHERE id = ANY($1) AND status = 'suspended')",
        )
        .bind(teams)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read whether a team is suspended: {e}"))
    }

    async fn give_up_secret(&self, at: &SecretPath) -> anyhow::Result<()> {
        let failed = |e: sqlx::Error| anyhow::anyhow!("Failed to give up a prepared secret: {e}");
        let mut conn = self.pool.acquire().await.map_err(failed)?;
        super::postgres_vault_delete_queue::due_now(&mut conn, &at.effective_mount(), at.path())
            .await
            .map_err(failed)
    }

    async fn owe_unnamed(&self, id: &CredentialBindingId, at: &SecretPath) -> anyhow::Result<bool> {
        let failed = |e: sqlx::Error| {
            anyhow::anyhow!("Failed to owe the delete of a value written for binding {id}: {e}")
        };
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // Locked, so a move that is being committed is seen.
        let row = sqlx::query(
            "SELECT tenant_id, secret_path FROM credential_bindings WHERE id = $1 FOR UPDATE",
        )
        .bind(id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        if let Some(row) = row {
            let tenant: String = row.try_get("tenant_id").map_err(failed)?;
            let path: String = row.try_get("secret_path").map_err(failed)?;
            let tenant = TenantId::from_string(&tenant)
                .map_err(|e| anyhow::anyhow!("credential binding {id} has tenant {tenant}: {e}"))?;
            let named = SecretPath::for_tenant(tenant, "kv", path);
            if named.effective_mount() == at.effective_mount() && named.path() == at.path() {
                return Ok(false);
            }
        }
        super::postgres_vault_delete_queue::enqueue_late(
            &mut tx,
            &at.effective_mount(),
            at.path(),
            false,
        )
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // OAuth pending state
    // -----------------------------------------------------------------------

    async fn save_oauth_state(
        &self,
        state: &str,
        binding_id: &CredentialBindingId,
        pkce_verifier: &str,
        redirect_uri: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            INSERT INTO oauth_pending_states (state, binding_id, pkce_verifier, redirect_uri, created_at)
            VALUES ($1, $2, $3, $4, NOW())
            "#,
        )
        .bind(state)
        .bind(binding_id.0)
        .bind(pkce_verifier)
        .bind(redirect_uri)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to save OAuth pending state: {e}"))?;
        Ok(())
    }

    async fn find_oauth_state(&self, state: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        let row = sqlx::query(
            "SELECT state, binding_id, pkce_verifier, redirect_uri, created_at FROM oauth_pending_states WHERE state = $1",
        )
        .bind(state)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to look up OAuth pending state: {e}"))?;

        let Some(row) = row else {
            return Ok(None);
        };

        let binding_id_uuid: Uuid = row.try_get("binding_id")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;

        Ok(Some(OAuthPendingState {
            state: row.try_get("state")?,
            binding_id: CredentialBindingId(binding_id_uuid),
            pkce_verifier: row.try_get("pkce_verifier")?,
            redirect_uri: row.try_get("redirect_uri")?,
            created_at,
        }))
    }

    async fn delete_oauth_state(&self, state: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM oauth_pending_states WHERE state = $1")
            .bind(state)
            .execute(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to delete OAuth pending state: {e}"))?;
        Ok(())
    }

    async fn delete_expired_oauth_states(&self, older_than: DateTime<Utc>) -> anyhow::Result<u64> {
        let result = sqlx::query("DELETE FROM oauth_pending_states WHERE created_at < $1")
            .bind(older_than)
            .execute(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to delete expired OAuth pending states: {e}"))?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod provider_storage_tests {
    use super::*;

    /// Test (d), the repository's half: a provider is stored as the
    /// registry's string, whatever it is, and reads back as it; a stored
    /// `google_mail` reads back as `google_mail`; an old `custom:` row reads
    /// as the name its user gave.
    #[test]
    fn a_provider_is_stored_and_read_back_as_its_string() {
        for name in ["google", "slack", "github", "openai", "imap", "google_mail"] {
            let stored = provider_to_str(&CredentialProvider::new(name));
            assert_eq!(stored, name);
            assert_eq!(str_to_provider(&stored).as_str(), name);
        }
        assert_eq!(str_to_provider("google_mail").as_str(), "google_mail");
        assert_eq!(str_to_provider("custom:gitlab").as_str(), "gitlab");
    }

    /// Test (d) against PostgreSQL through PgBouncer, in a database of its
    /// own holding every migration (`test_db`): an OAuth2 binding of the registry entry `google` round-trips as
    /// `google`; a row stored as `google_mail` reads back as `google_mail`;
    /// a row stored as `custom:gitlab` reads as `gitlab` and answers the
    /// grant query for `gitlab`.
    #[tokio::test]
    async fn providers_round_trip_through_postgres_as_their_strings() {
        use crate::domain::credential::{
            CredentialBindingId, CredentialBindingRepository, CredentialMetadata, CredentialScope,
            CredentialStatus, CredentialType, GrantTarget, UserCredentialBinding,
        };
        use crate::domain::secrets::SecretPath;

        let Some(db) = crate::infrastructure::repositories::test_db::TestDb::migrated().await
        else {
            return;
        };
        let pool = db.pool.clone();
        let repo = PostgresCredentialBindingRepository::new(pool.clone());
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let binding = |provider: &str, credential_type: CredentialType| {
            let id = CredentialBindingId::new();
            UserCredentialBinding {
                id,
                owner_user_id: "owner-sub".to_string(),
                tenant_id: tenant.clone(),
                credential_type,
                provider: CredentialProvider::new(provider),
                secret_path: SecretPath::for_tenant(tenant.clone(), "kv", format!("c/{}", id.0)),
                scope: CredentialScope::Personal,
                status: CredentialStatus::Active,
                metadata: CredentialMetadata {
                    label: provider.to_string(),
                    tags: None,
                    service_url: None,
                    external_account_id: None,
                    oauth_scopes: None,
                    mailbox: None,
                    reach: None,
                    calendar: None,
                    credential_template: None,
                    secret_replaced_at: None,
                    app: None,
                },
                grants: Vec::new(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }
        };
        let raw = |id: CredentialBindingId| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT provider FROM credential_bindings WHERE id = $1",
                )
                .bind(id.0)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        let google = binding("google", CredentialType::OAuth2);
        repo.save(&google).await.unwrap();
        assert_eq!(raw(google.id).await, "google");
        let read = repo.find_by_id(&google.id).await.unwrap().unwrap();
        assert_eq!(read.provider.as_str(), "google");
        assert_eq!(read.credential_type, CredentialType::OAuth2);

        let old = binding("google_mail", CredentialType::Mailbox);
        repo.save(&old).await.unwrap();
        assert_eq!(raw(old.id).await, "google_mail");
        let read = repo.find_by_id(&old.id).await.unwrap().unwrap();
        assert_eq!(read.provider.as_str(), "google_mail");

        let mut gitlab = binding("gitlab", CredentialType::Secret);
        gitlab.add_grant(GrantTarget::AllAgents, "owner-sub".to_string());
        repo.save(&gitlab).await.unwrap();
        sqlx::query("UPDATE credential_bindings SET provider = 'custom:gitlab' WHERE id = $1")
            .bind(gitlab.id.0)
            .execute(&pool)
            .await
            .unwrap();
        let read = repo.find_by_id(&gitlab.id).await.unwrap().unwrap();
        assert_eq!(read.provider.as_str(), "gitlab");
        let grants = repo
            .find_active_grants_for_target(
                &tenant,
                "owner-sub",
                &CredentialProvider::new("gitlab"),
                &GrantTarget::AllAgents,
            )
            .await
            .unwrap();
        assert_eq!(grants.len(), 1, "the old custom: row answers its name");

        db.drop().await;
    }
}
