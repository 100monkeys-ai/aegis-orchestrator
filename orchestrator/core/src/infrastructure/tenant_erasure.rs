// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # What a deleted tenant owned is erased
//!
//! [`GRACE_DAYS`] after a person's or a team's tenant is marked deleted, its
//! secrets and its files go first, then its rows, in batches. A pass that
//! stops part-way is taken up by the next one. The tenant's own row stays,
//! without its name, with its billing records and one audit row that says when
//! it was erased, how many rows went and what is left.
//!
//! Off by default (`spec.tenant_erasure.enabled`): a pass then counts what it
//! would erase, and erases nothing.
//!
//! A tenant is left whole, and reported, while something outside it stands on
//! what it owns, or a bill of it is still owed ([`BLOCKERS`]): a foreign key
//! would take the other tenant's row along, or its files lie under this
//! tenant's directory. That needs a person.
//!
//! Every table is named: in [`ERASED`], [`ERASED_LAST`] or [`OF_PERSON`], in
//! [`KEPT`] with the reason, or in [`NOT_ONE_TENANTS`]. A test fails when a
//! migration adds one that is named nowhere.
//!
//! Not covered, and named in the audit row: vectors (Cortex has no removal by
//! tenant), database backups, which end on their own period, and the files of
//! a volume on another machine.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** The erase of a deleted tenant

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::application::vault_delete_outbox::owned_tree;
use crate::domain::storage::{StorageError, StorageProvider};
use crate::domain::team::MembershipRepository;
use crate::domain::tenant::TenantId;
use crate::infrastructure::admin_audit::append_admin_audit;
use crate::infrastructure::iam::keycloak_admin_client::KeycloakAdminClient;
use crate::infrastructure::repositories::postgres_team::PgMembershipRepository;
use crate::infrastructure::repositories::postgres_vault_delete_queue::enqueue_late;

/// How long a tenant marked deleted can still be restored. Short of 30 days,
/// so that an erase that has to be tried again still ends within them.
pub const GRACE_DAYS: i64 = 21;
/// How often the duty runs.
pub const PASS_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const TENANTS_PER_PASS: i64 = 20;
const ROWS_PER_BATCH: i64 = 1000;
/// The audit action that marks a tenant as erased.
pub const ERASED_ACTION: &str = "tenant.erased";
/// Where the node's storage keeps a tenant's files, each in a directory of the
/// tenant's own: those of its volumes, and those of its OpenDAL volumes.
const FILE_ROOTS: [&str; 2] = ["/aegis/volumes", "/aegis/opendal/volumes"];
/// What an erase does not reach, as its audit row names it.
const LEFT: [&str; 2] = ["vectors", "backups"];

const OF_TENANT: &str = "x.tenant_id = $1";
/// The tenant's own counts, and those of each person in it, which are kept
/// under `<tenant>:<person>`.
const OF_SCOPE: &str = "(x.scope_type = 'tenant' AND x.scope_id = $1) \
     OR (x.scope_type = 'user' AND starts_with(x.scope_id, $1 || ':'))";

/// The rows whose `$column` is the id of a row that `$parent` holds of the
/// tenant.
macro_rules! of {
    ($column:literal, $parent:literal) => {
        concat!(
            "x.",
            $column,
            " IN (SELECT id FROM ",
            $parent,
            " WHERE tenant_id = $1)"
        )
    };
}

/// The rows a tenant owns, children before parents: the table, and which of
/// its rows (`x`) are the tenant's (`$1`).
pub const ERASED: &[(&str, &str)] = &[
    (
        "storage_events",
        "x.volume_id IN (SELECT id FROM volumes WHERE tenant_id = $1) \
         OR x.execution_id IN (SELECT id FROM executions WHERE tenant_id = $1) \
         OR x.workflow_execution_id IN (SELECT id FROM workflow_executions WHERE tenant_id = $1) \
         OR x.harness_execution_id IN (SELECT id FROM harness_executions WHERE tenant_id = $1)",
    ),
    (
        "execution_events",
        "x.execution_id IN (SELECT id FROM workflow_executions WHERE tenant_id = $1) \
         OR x.execution_id IN (SELECT id FROM executions WHERE tenant_id = $1)",
    ),
    (
        "execution_event_receipts",
        of!("execution_id", "workflow_executions"),
    ),
    (
        "container_run_output_receipts",
        of!("execution_id", "workflow_executions"),
    ),
    (
        "seal_sessions",
        "x.body->>'tenant_id' = $1 \
         OR x.execution_id IN (SELECT id FROM executions WHERE tenant_id = $1) \
         OR x.agent_id IN (SELECT id FROM agents WHERE tenant_id = $1)",
    ),
    ("goal_evaluations", of!("goal_id", "goals")),
    ("goals", OF_TENANT),
    ("schedule_fires", of!("schedule_id", "schedules")),
    ("schedules", OF_TENANT),
    ("tool_approval_requests", OF_TENANT),
    ("tool_approval_policies", OF_TENANT),
    ("harness_executions", OF_TENANT),
    ("run_artifacts", OF_TENANT),
    ("ci_cache_entries", OF_TENANT),
    ("run_archive_renders", OF_TENANT),
    ("publish_bindings", OF_TENANT),
    ("stimulus_receipts", OF_TENANT),
    ("webhook_sources", OF_TENANT),
    ("deploy_environment_entries", OF_TENANT),
    ("deploy_environments", OF_TENANT),
    ("provider_state_applies", OF_TENANT),
    ("provider_apply_holds", OF_TENANT),
    ("provider_read_confirmations", OF_TENANT),
    ("provider_states", OF_TENANT),
    ("provider_registrations", OF_TENANT),
    ("provider_registration_versions", OF_TENANT),
    ("host_state_host_applies", OF_TENANT),
    ("host_state_applied_versions", OF_TENANT),
    ("host_states", OF_TENANT),
    ("edge_hub_ring_moves", OF_TENANT),
    ("edge_hub_ring_members", of!("ring_id", "edge_hub_rings")),
    ("edge_hub_rings", OF_TENANT),
    ("edge_spokes", OF_TENANT),
    ("edge_secrets_sent", OF_TENANT),
    (
        "edge_stream_owners",
        "x.edge_node_id IN (SELECT node_id FROM edge_daemons WHERE tenant_id = $1)",
    ),
    ("fleet_command_owners", OF_TENANT),
    ("enrollment_tokens", OF_TENANT),
    ("edge_groups", OF_TENANT),
    ("edge_daemons", OF_TENANT),
    ("workload_identity_bindings", OF_TENANT),
    (
        "workload_identity_subject_jtis",
        of!("issuer_id", "workload_identity_issuers"),
    ),
    ("workload_identity_issuers", OF_TENANT),
    ("canvas_sessions", OF_TENANT),
    ("git_repo_run_holds", of!("binding_id", "git_repo_bindings")),
    ("git_repo_bindings", OF_TENANT),
    ("git_step_locks", of!("volume_id", "volumes")),
    (
        "credential_grants",
        of!("binding_id", "credential_bindings"),
    ),
    (
        "oauth_pending_states",
        of!("binding_id", "credential_bindings"),
    ),
    ("credential_bindings", OF_TENANT),
    ("script_versions", of!("script_id", "scripts")),
    ("scripts", OF_TENANT),
    ("profile_bindings", of!("profile_id", "profiles")),
    ("profiles", OF_TENANT),
    ("mcp_connections", "x.workspace_tenant_id = $1"),
    ("api_keys", "x.tenant_id = $1 OR x.workspace_tenant_id = $1"),
    ("network_events", OF_TENANT),
    ("execution_steps", OF_TENANT),
    ("executions", OF_TENANT),
    ("workflow_step_output", of!("log_id", "workflow_step_tries")),
    ("workflow_step_tries", OF_TENANT),
    ("workflow_starts", OF_TENANT),
    ("step_room", OF_TENANT),
    (
        "step_room_run_turn",
        of!("execution_id", "workflow_executions"),
    ),
    ("step_room_turn", "x.customer = $1"),
    (
        "workflow_execution_blackboard_pre_088",
        of!("execution_id", "workflow_executions"),
    ),
    ("workflow_executions", OF_TENANT),
    ("workflow_definitions", OF_TENANT),
    ("agent_versions", OF_TENANT),
    (
        "network_any_public_host_grants",
        of!("workflow_id", "workflows"),
    ),
    ("security_contexts", OF_TENANT),
    ("rate_limit_overrides", OF_TENANT),
    ("rate_limit_counters", OF_SCOPE),
    ("usage_report_receipts", OF_SCOPE),
    ("config_layers", "x.scope = 'tenant' AND x.scope_key = $1"),
    ("team_invitations", of!("team_id", "teams")),
    ("team_ownership_offers", of!("team_id", "teams")),
    ("team_memberships", of!("team_id", "teams")),
    ("teams", OF_TENANT),
];

/// What other rows stand on: erased after [`ERASED`]. A volume on another
/// machine is not among them: its row goes with the audit row that names it.
pub const ERASED_LAST: &[(&str, &str)] = &[
    ("agents", OF_TENANT),
    ("workflows", OF_TENANT),
    ("volume_leases", of!("volume_id", "volumes")),
    ("volume_mounts", of!("volume_id", "volumes")),
    (
        "volumes",
        "x.tenant_id = $1 AND x.backend->>'type' IS DISTINCT FROM 'seal'",
    ),
];

/// The rows kept under a person's own id (`$1`) and no tenant's: they go with
/// the person's tenant.
pub const OF_PERSON: &[(&str, &str)] = &[
    ("mcp_connections", "x.user_id = $1"),
    (
        "rate_limit_overrides",
        "x.user_id = $1 AND x.tenant_id IS NULL",
    ),
    (
        "rate_limit_counters",
        "x.scope_type = 'user' AND x.scope_id = $1",
    ),
    (
        "usage_report_receipts",
        "x.scope_type = 'user' AND x.scope_id = $1",
    ),
];

/// Tables that hold something of a tenant and that an erase leaves, and why.
pub const KEPT: &[(&str, &str)] = &[
    (
        "tenants",
        "its row says that the tenant was deleted and holds its slug; its name goes",
    ),
    (
        "tenant_subscriptions",
        "billing records are kept for as long as the law requires",
    ),
    ("team_plan_grants", "a billing record"),
    ("team_plan_ends", "a billing record"),
    (
        "pending_team_bills",
        "a bill still owed: while there is one, the tenant is not erased",
    ),
    (
        "admin_audit_log",
        "what an operator did stays on record, without what the tenant's rows held",
    ),
    ("operator_escalations", "a record of an operator's act"),
    ("operator_escalation_codes", "a record of an operator's act"),
    (
        "pending_vault_deletes",
        "what the vault has still to remove; each goes when it is done",
    ),
    (
        "edge_token_blacklist",
        "refuses the tokens of its machines until they expire, and goes then",
    ),
    (
        "machine_token_reads",
        "goes by itself soon after the token it counts has expired",
    ),
];

/// Tables that hold nothing of one tenant: the platform's own and its nodes'.
pub const NOT_ONE_TENANTS: &[&str] = &[
    "cluster_duties",
    "cluster_enrolment_tokens",
    "cluster_member_hosts",
    "cluster_nodes",
    "data_steps",
    "identity_realms",
    "mcp_registered_clients",
    "node_challenges",
    "node_config_versions",
    "node_drains",
    "node_runtime_registry_assignments",
    "registered_nodes",
    "seal_replay_nonces",
    "step_room_lent",
    "stimulus_idempotency",
    "storage_root_marks",
];

/// What stops an erase: what it is, and how many there are.
const BLOCKERS: [(&str, &str); 8] = [
    (
        "a change of its seats is not confirmed by Stripe",
        "SELECT count(*) FROM pending_team_bills x WHERE x.tenant_id = $1",
    ),
    (
        "the person still owns teams",
        "SELECT count(*) FROM teams o \
         WHERE o.tenant_id <> $1 AND 'u-' || replace(o.owner_user_id, '-', '') = $1",
    ),
    (
        "runs of another tenant use its agents",
        "SELECT count(*) FROM executions o JOIN agents x ON x.id = o.agent_id \
         WHERE x.tenant_id = $1 AND o.tenant_id <> $1",
    ),
    (
        "runs of another tenant use its workflows",
        "SELECT count(*) FROM workflow_executions o JOIN workflows x ON x.id = o.workflow_id \
         WHERE x.tenant_id = $1 AND o.tenant_id <> $1",
    ),
    (
        "git bindings of another tenant use its volumes",
        "SELECT count(*) FROM git_repo_bindings o JOIN volumes x ON x.id = o.volume_id \
         WHERE x.tenant_id = $1 AND o.tenant_id <> $1",
    ),
    (
        "canvas sessions of another tenant use its volumes",
        "SELECT count(*) FROM canvas_sessions o JOIN volumes x ON x.id = o.workspace_volume_id \
         WHERE x.tenant_id = $1 AND o.tenant_id <> $1",
    ),
    (
        "volumes of another tenant lie in its directory",
        "SELECT count(*) FROM volumes o WHERE o.tenant_id <> $1 \
         AND o.status #>> '{}' <> 'deleted' \
         AND starts_with(COALESCE(o.backend->>'remote_path', o.backend->>'path'), \
                         '/aegis/volumes/' || $1 || '/')",
    ),
    // An OpenDAL volume's record names no path: its files lie under the
    // tenant's directory of their own root. Another machine's are not here.
    (
        "volumes of its own lie outside its directory",
        "SELECT count(*) FROM volumes x WHERE x.tenant_id = $1 \
         AND x.status #>> '{}' <> 'deleted' \
         AND COALESCE(x.backend->>'type', '') NOT IN ('open-dal', 'seal') \
         AND NOT COALESCE(starts_with(COALESCE(x.backend->>'remote_path', x.backend->>'path'), \
                                      '/aegis/volumes/' || $1 || '/'), FALSE)",
    ),
];

/// The deleted tenants of persons and teams whose time is over and that no
/// audit row since says are erased. An organisation's, and those many people
/// share, are never taken.
const DUE_SQL: &str = "SELECT t.slug::text FROM tenants t \
     WHERE t.status = 'deleted' AND t.deleted_at < $1 \
       AND (starts_with(t.slug::text, 'u-') OR starts_with(t.slug::text, 't-')) \
       AND NOT EXISTS (SELECT 1 FROM admin_audit_log a WHERE a.action = $2 \
                       AND a.target_resource = 'tenant:' || t.slug \
                       AND a.created_at > t.deleted_at) \
     ORDER BY t.deleted_at LIMIT $3";

/// The persons' tenants that are erased, by an audit row older than `$2`.
const ERASED_PERSONS_SQL: &str = "SELECT t.slug::text FROM tenants t \
     WHERE t.status = 'deleted' AND starts_with(t.slug::text, 'u-') \
       AND EXISTS (SELECT 1 FROM admin_audit_log a WHERE a.action = $1 \
                   AND a.target_resource = 'tenant:' || t.slug \
                   AND a.created_at > t.deleted_at AND a.created_at < $2) \
     ORDER BY t.deleted_at";

/// Held by every batch: a tenant restored meanwhile loses nothing more.
const STILL_DUE_SQL: &str = "SELECT 1 FROM tenants \
     WHERE slug = $1 AND status = 'deleted' AND deleted_at < $2 FOR SHARE";

/// The volumes whose files are on another machine.
const ELSEWHERE_SQL: &str = "SELECT count(*) FROM volumes x \
     WHERE x.tenant_id = $1 AND x.backend->>'type' = 'seal'";

/// Take those volumes' rows, and say which and where they are.
const TAKE_ELSEWHERE_SQL: &str = "DELETE FROM volumes x \
     WHERE x.tenant_id = $1 AND x.backend->>'type' = 'seal' \
     RETURNING x.id, x.backend->>'node_id'";

/// How one tenant's pass ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Erasing is off: the rows are what an erase would take.
    Counted,
    Erased,
    /// Nothing was touched, for these reasons.
    Blocked(Vec<String>),
    /// Restored while the pass ran, or rows are left: the next pass goes on.
    Unfinished,
}

/// One tenant's pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erasure {
    pub tenant: String,
    pub outcome: Outcome,
    /// Rows by table, without the tables that held none.
    pub rows: BTreeMap<&'static str, i64>,
}

/// Removes a person's login, which holds their name and address.
#[async_trait]
pub trait LoginRemoval: Send + Sync {
    /// A login that is not there is removed already.
    async fn remove(&self, sub: &str) -> anyhow::Result<()>;
}

#[async_trait]
impl LoginRemoval for KeycloakAdminClient {
    async fn remove(&self, sub: &str) -> anyhow::Result<()> {
        Ok(self.remove_user("zaru-consumer", sub).await?)
    }
}

pub struct TenantErasure {
    pool: PgPool,
    storage: Arc<dyn StorageProvider>,
    logins: Option<Arc<dyn LoginRemoval>>,
    enabled: bool,
}

impl TenantErasure {
    pub fn new(pool: PgPool, storage: Arc<dyn StorageProvider>, enabled: bool) -> Self {
        Self {
            pool,
            storage,
            logins: None,
            enabled,
        }
    }

    /// Remove a person's login with their personal tenant. Without it, such an
    /// erase is not begun.
    pub fn with_logins(mut self, logins: Arc<dyn LoginRemoval>) -> Self {
        self.logins = Some(logins);
        self
    }

    /// Take every tenant that is due, one after the other. One that fails is
    /// logged and holds up none of the others.
    pub async fn pass(&self, now: DateTime<Utc>) -> anyhow::Result<Vec<Erasure>> {
        let cutoff = now - chrono::Duration::days(GRACE_DAYS);
        let due: Vec<String> = sqlx::query_scalar(DUE_SQL)
            .bind(cutoff)
            .bind(ERASED_ACTION)
            .bind(TENANTS_PER_PASS)
            .fetch_all(&self.pool)
            .await
            .context("the deleted tenants could not be read")?;
        let mut passes = Vec::new();
        for tenant in due {
            match self.take(&tenant, cutoff).await {
                Ok(pass) => {
                    match &pass.outcome {
                        Outcome::Counted => {
                            info!(tenant = %pass.tenant, rows = ?pass.rows, "a deleted tenant would be erased; erasing is off")
                        }
                        Outcome::Erased => {
                            info!(tenant = %pass.tenant, rows = ?pass.rows, "a deleted tenant was erased")
                        }
                        Outcome::Blocked(why) => {
                            warn!(tenant = %pass.tenant, ?why, "a deleted tenant is not erased: a person has to look")
                        }
                        Outcome::Unfinished => {
                            warn!(tenant = %pass.tenant, rows = ?pass.rows, "a deleted tenant is not wholly erased yet")
                        }
                    }
                    passes.push(pass);
                }
                Err(e) => {
                    error!(tenant = %tenant, error = %format!("{e:#}"), "a deleted tenant could not be erased")
                }
            }
        }
        Ok(passes)
    }

    /// The persons who have been erased for a day, by the id of their login,
    /// for the web client to erase what it holds of them. All of them each
    /// time: one it was not told of, or holds again from a backup, is still
    /// named. Nobody while erasing is off.
    pub async fn erased_persons(&self, now: DateTime<Utc>) -> anyhow::Result<Vec<String>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        let slugs: Vec<String> = sqlx::query_scalar(ERASED_PERSONS_SQL)
            .bind(ERASED_ACTION)
            .bind(now - chrono::Duration::days(1))
            .fetch_all(&self.pool)
            .await
            .context("the erased persons could not be read")?;
        Ok(slugs
            .iter()
            .filter_map(|slug| TenantId::from_string(slug).ok()?.consumer_user_sub())
            .collect())
    }

    async fn take(&self, tenant: &str, cutoff: DateTime<Utc>) -> anyhow::Result<Erasure> {
        let ended = |outcome, rows| Erasure {
            tenant: tenant.to_string(),
            outcome,
            rows,
        };
        let why = self.blockers(tenant).await?;
        if !why.is_empty() {
            return Ok(ended(Outcome::Blocked(why), BTreeMap::new()));
        }
        let id = TenantId::from_string(tenant).context("its slug is no tenant's")?;
        let person = id.consumer_user_sub();
        let owned = owned_rows(tenant, person.as_deref());
        if !self.enabled {
            let mut rows = self.count(&owned).await?;
            let elsewhere: i64 = sqlx::query_scalar(ELSEWHERE_SQL)
                .bind(tenant)
                .fetch_one(&self.pool)
                .await
                .context("its volumes on other machines could not be counted")?;
            add(&mut rows, "volumes", elsewhere);
            return Ok(ended(Outcome::Counted, rows));
        }
        let login = match &person {
            Some(sub) => Some((
                sub,
                self.logins
                    .as_ref()
                    .context("no Keycloak administrator is configured to remove its login")?,
            )),
            None => None,
        };

        // The secrets and the files first: no row is gone while its files are
        // still there.
        if !self.owe_secrets(&id, cutoff).await? {
            return Ok(ended(Outcome::Unfinished, BTreeMap::new()));
        }
        for root in FILE_ROOTS {
            match self
                .storage
                .delete_directory(&format!("{root}/{tenant}"))
                .await
            {
                Ok(()) | Err(StorageError::NotFound(_)) => {}
                Err(e) => return Err(e).context("its files could not be removed"),
            }
        }

        let mut rows = BTreeMap::new();
        for (table, which, key) in &owned {
            let sql = format!(
                "DELETE FROM {table} WHERE ctid = ANY(ARRAY(\
                 SELECT x.ctid FROM {table} x WHERE {which} LIMIT {ROWS_PER_BATCH}))"
            );
            let (gone, due) = self
                .in_batches(tenant, cutoff, &sql, key)
                .await
                .with_context(|| format!("its rows of {table} could not be deleted"))?;
            add(&mut rows, table, gone);
            if !due {
                return Ok(ended(Outcome::Unfinished, rows));
            }
        }
        let (_, due) = self
            .in_batches(tenant, cutoff, &empty_audit_sql(), &names_tenant(tenant))
            .await
            .context("the audit rows that name it could not be emptied")?;
        if !due || !self.count(&owned).await?.is_empty() {
            return Ok(ended(Outcome::Unfinished, rows));
        }

        // The login is the last of what is outside the database: without it
        // nobody can ask again for this person.
        if let Some((sub, logins)) = login {
            self.end_memberships(sub).await?;
            logins
                .remove(sub)
                .await
                .context("its login could not be removed")?;
        }

        let mut tx = self.pool.begin().await?;
        if !holds(&mut tx, tenant, cutoff).await? {
            return Ok(ended(Outcome::Unfinished, rows));
        }
        // In one transaction with the row that names them: were it to stop in
        // between, nobody would know which files are left.
        let elsewhere: Vec<(Uuid, Option<String>)> = sqlx::query_as(TAKE_ELSEWHERE_SQL)
            .bind(tenant)
            .fetch_all(&mut *tx)
            .await
            .context("its volumes on other machines could not be deleted")?;
        add(&mut rows, "volumes", elsewhere.len() as i64);
        let elsewhere: Vec<_> = elsewhere
            .into_iter()
            .map(|(volume, machine)| serde_json::json!({ "volume": volume, "machine": machine }))
            .collect();
        sqlx::query("UPDATE tenants SET display_name = slug, updated_at = NOW() WHERE slug = $1")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        append_admin_audit(
            &mut tx,
            "system",
            ERASED_ACTION,
            &format!("tenant:{tenant}"),
            None,
            Some(serde_json::json!({
                "rows": rows,
                "complete": false,
                "left": LEFT,
                "files_on_other_machines": elsewhere,
            })),
        )
        .await?;
        tx.commit().await?;
        Ok(ended(Outcome::Erased, rows))
    }

    /// Why the tenant is left whole, in words.
    async fn blockers(&self, tenant: &str) -> anyhow::Result<Vec<String>> {
        let mut why = Vec::new();
        for (reason, sql) in BLOCKERS {
            let count: i64 = sqlx::query_scalar(sql)
                .bind(tenant)
                .fetch_one(&self.pool)
                .await
                .with_context(|| format!("could not check whether {reason}"))?;
            if count > 0 {
                why.push(format!("{reason} ({count})"));
            }
        }
        Ok(why)
    }

    /// Owe the vault the removal of the tenant's whole tree. Asked again, it
    /// is owed once. False when the tenant is not due any more.
    async fn owe_secrets(&self, id: &TenantId, cutoff: DateTime<Utc>) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        if !holds(&mut tx, id.as_str(), cutoff).await? {
            return Ok(false);
        }
        if let Some((mount, path)) = owned_tree(id) {
            enqueue_late(&mut tx, &mount, &path, true)
                .await
                .context("the removal of its secrets could not be queued")?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// End the person's memberships as any membership ends: what they kept to
    /// themselves in a team goes, and the team's seats and bill follow.
    async fn end_memberships(&self, sub: &str) -> anyhow::Result<()> {
        let memberships = PgMembershipRepository::new(self.pool.clone());
        for membership in memberships
            .find_active_for_user(sub)
            .await
            .context("its memberships could not be read")?
        {
            memberships
                .revoke(&membership.team_id, sub)
                .await
                .context("a membership of its could not be ended")?;
        }
        Ok(())
    }

    /// Run `sql` for `key`, each time in a transaction of its own, until it
    /// changes no row. How many it changed, and whether the tenant is still
    /// due: once it is not, nothing more is changed.
    async fn in_batches(
        &self,
        tenant: &str,
        cutoff: DateTime<Utc>,
        sql: &str,
        key: &str,
    ) -> anyhow::Result<(i64, bool)> {
        let mut changed = 0;
        loop {
            let mut tx = self.pool.begin().await?;
            if !holds(&mut tx, tenant, cutoff).await? {
                return Ok((changed, false));
            }
            let batch = sqlx::query(sql)
                .bind(key)
                .execute(&mut *tx)
                .await?
                .rows_affected() as i64;
            tx.commit().await?;
            if batch == 0 {
                return Ok((changed, true));
            }
            changed += batch;
        }
    }

    /// The rows by table, without the tables that hold none.
    async fn count(&self, owned: &[OwnedRows<'_>]) -> anyhow::Result<BTreeMap<&'static str, i64>> {
        let mut rows = BTreeMap::new();
        for (table, which, key) in owned {
            let count: i64 =
                sqlx::query_scalar(&format!("SELECT count(*) FROM {table} x WHERE {which}"))
                    .bind(*key)
                    .fetch_one(&self.pool)
                    .await
                    .with_context(|| format!("its rows of {table} could not be counted"))?;
            add(&mut rows, table, count);
        }
        Ok(rows)
    }
}

/// A table, which of its rows are meant, and the `$1` that says whose.
type OwnedRows<'a> = (&'static str, &'static str, &'a str);

/// Everything an erase takes of `tenant`, and of the `person` whose own it is,
/// in the order it is taken.
fn owned_rows<'a>(tenant: &'a str, person: Option<&'a str>) -> Vec<OwnedRows<'a>> {
    let mut owned: Vec<OwnedRows<'a>> = ERASED
        .iter()
        .chain(ERASED_LAST)
        .map(|(table, which)| (*table, *which, tenant))
        .collect();
    if let Some(sub) = person {
        owned.extend(OF_PERSON.iter().map(|(table, which)| (*table, *which, sub)));
    }
    owned
}

fn add(rows: &mut BTreeMap<&'static str, i64>, table: &'static str, count: i64) {
    if count > 0 {
        *rows.entry(table).or_insert(0) += count;
    }
}

/// Take what the audit rows held that match `$1` in any part. The row of an
/// erase holds nothing of the tenant's.
fn empty_audit_sql() -> String {
    format!(
        "UPDATE admin_audit_log SET before_state = NULL, after_state = NULL \
         WHERE id = ANY(ARRAY(SELECT a.id FROM admin_audit_log a \
             WHERE a.action <> '{ERASED_ACTION}' \
               AND (a.before_state IS NOT NULL OR a.after_state IS NOT NULL) \
               AND concat_ws(' ', a.target_resource, a.before_state::text, a.after_state::text) \
                   ~ $1 \
             LIMIT {ROWS_PER_BATCH}))"
    )
}

/// The pattern of a text that names `tenant`, by its slug or by its mount in
/// the vault, and not one whose slug only begins or ends alike. In the text of
/// a JSON value a line break is a backslash and a letter.
fn names_tenant(tenant: &str) -> String {
    format!(r"(^|[^A-Za-z0-9_-]|\\[nrt])(tenant-)?{tenant}($|[^A-Za-z0-9_-])")
}

/// Whether the tenant is still deleted and due, held so until `tx` ends.
async fn holds(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    cutoff: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(STILL_DUE_SQL)
        .bind(tenant)
        .bind(cutoff)
        .fetch_optional(tx)
        .await?
        .is_some())
}
