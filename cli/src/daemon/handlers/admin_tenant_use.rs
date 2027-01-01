// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a tenant uses and holds, for operators (AEGIS ADR-073 §6, clause 8).
//!
//! - The list and the detail of `handlers::admin_tenants` hold, for each
//!   tenant, `current_executions`, `current_agents` and
//!   `storage_reserved_bytes`: what the checks of a start, a deploy and a new
//!   volume count. The list holds the `tier` too, the detail `model_use`:
//!   `tokens` and `calls` as the rate limits count them over the open windows
//!   of `window_days`, the oldest opened at `since`. Each that cannot be read
//!   is `null`, never 0.
//! - `GET /v1/admin/tenants/{slug}/storage` measures what the files take now:
//!   `volumes`, how many of them are `unread`, and the `used_bytes` of the
//!   others, `null` when none could be read. It walks the storage, so it is
//!   asked for by itself and ends after [`MEASURING`].
//! - `GET /v1/admin/tenants/{slug}/users`, `/agents` and `/executions`, each
//!   with `?limit=&offset=`, answer JSON arrays: [`DEFAULT_ROWS`] unless
//!   asked, at most [`MAX_ROWS`]. They hold no content of a run and no
//!   person's name or address.
//! - Every operator role reads; nobody else does.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::Extension;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use serde_json::{json, Value};

use aegis_orchestrator_core::application::volume_manager::VolumeService;
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::rate_limit::RateLimitBucket;
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantTier};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::VolumeId;
use aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminClient;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant_use::{
    CountedVolume, ModelUse, PostgresTenantUse, TenantAgent, TenantRun, TenantUsePart, TenantUser,
};

use super::admin_tenants::{
    no_store, page_of, store_failed, tenant_named, AdminTenantsState, ListParams,
};

/// The rows of a tenant's users, agents or runs one request answers.
const DEFAULT_ROWS: usize = 50;
const MAX_ROWS: usize = 200;
/// How long one request measures a tenant's files.
const MEASURING: Duration = Duration::from_secs(20);
/// How many volumes one request measures, and how many of them at once.
const MAX_MEASURED: usize = 200;
const MEASURED_AT_ONCE: usize = 8;

/// What the routes ask of the stores of a tenant's use.
#[async_trait::async_trait]
pub(crate) trait TenantUse: Send + Sync {
    /// The tier each tenant is held to.
    async fn tiers(&self, tenants: &[TenantId]) -> anyhow::Result<HashMap<TenantId, TenantTier>>;
    /// How much of `part` each tenant uses, as the quota checks count it.
    async fn counted(
        &self,
        part: TenantUsePart,
        tenants: &[TenantId],
    ) -> anyhow::Result<HashMap<TenantId, u64>>;
    async fn model_use(&self, tenant: &TenantId) -> anyhow::Result<ModelUse>;
    async fn volumes(&self, tenant: &TenantId) -> anyhow::Result<Vec<CountedVolume>>;
    /// What a volume's files take, asked of its storage.
    async fn volume_bytes(&self, volume: VolumeId) -> anyhow::Result<u64>;
    async fn users(
        &self,
        tenant: &Tenant,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantUser>>;
    async fn agents(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantAgent>>;
    async fn runs(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantRun>>;
}

/// [`TenantUse`] over the daemon's Postgres, its storage and Keycloak.
pub(crate) struct DaemonTenantUse {
    pub(crate) stored: PostgresTenantUse,
    pub(crate) volumes: Arc<dyn VolumeService>,
    /// Who knows the users of a tenant with a realm of its own.
    pub(crate) keycloak: Option<Arc<KeycloakAdminClient>>,
}

#[async_trait::async_trait]
impl TenantUse for DaemonTenantUse {
    async fn tiers(&self, tenants: &[TenantId]) -> anyhow::Result<HashMap<TenantId, TenantTier>> {
        Ok(self.stored.tiers(tenants).await?)
    }

    async fn counted(
        &self,
        part: TenantUsePart,
        tenants: &[TenantId],
    ) -> anyhow::Result<HashMap<TenantId, u64>> {
        Ok(self.stored.counted(part, tenants).await?)
    }

    async fn model_use(&self, tenant: &TenantId) -> anyhow::Result<ModelUse> {
        Ok(self.stored.model_use(tenant).await?)
    }

    async fn volumes(&self, tenant: &TenantId) -> anyhow::Result<Vec<CountedVolume>> {
        Ok(self.stored.volumes(tenant).await?)
    }

    async fn volume_bytes(&self, volume: VolumeId) -> anyhow::Result<u64> {
        self.volumes.get_volume_usage(volume).await
    }

    async fn users(
        &self,
        tenant: &Tenant,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantUser>> {
        // A person's own tenant is theirs alone.
        if let Some(person) = tenant.slug.consumer_user_sub() {
            let only = TenantUser {
                user_id: person,
                role: None,
                since: Some(tenant.created_at),
            };
            return Ok(if offset == 0 { vec![only] } else { Vec::new() });
        }
        if tenant.is_team() {
            return Ok(self
                .stored
                .team_members(&tenant.slug, limit, offset)
                .await?);
        }
        let Some(keycloak) = &self.keycloak else {
            anyhow::bail!("this node has no access to Keycloak, which holds the realm's users");
        };
        let users = keycloak
            .realm_users_page(&tenant.keycloak_realm, offset, limit)
            .await?;
        Ok(users
            .into_iter()
            .map(|user| TenantUser {
                user_id: user.id,
                role: None,
                since: DateTime::<Utc>::from_timestamp_millis(user.created_timestamp),
            })
            .collect())
    }

    async fn agents(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantAgent>> {
        Ok(self.stored.agents(tenant, limit, offset).await?)
    }

    async fn runs(
        &self,
        tenant: &TenantId,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<TenantRun>> {
        Ok(self.stored.runs(tenant, limit, offset).await?)
    }
}

/// What was read, or `None` with the failure in the log.
fn or_unread<T>(what: &str, read: anyhow::Result<T>) -> Option<T> {
    read.inspect_err(|e| tracing::warn!(error = %e, what, "A part of the tenants' use is unread"))
        .ok()
}

/// The tiers of a page of tenants; `None` when they cannot be read.
pub(crate) async fn tiers_of(
    uses: &dyn TenantUse,
    tenants: &[TenantId],
) -> Option<HashMap<TenantId, TenantTier>> {
    or_unread("tier", uses.tiers(tenants).await)
}

/// What a page of tenants uses, each part read once for all of them.
pub(crate) struct CountedUse {
    parts: [(&'static str, Option<HashMap<TenantId, u64>>); 3],
}

impl CountedUse {
    pub(crate) async fn read(uses: &dyn TenantUse, tenants: &[TenantId]) -> Self {
        let (executions, agents, storage) = tokio::join!(
            uses.counted(TenantUsePart::Executions, tenants),
            uses.counted(TenantUsePart::Agents, tenants),
            uses.counted(TenantUsePart::Storage, tenants),
        );
        let parts = [
            ("current_executions", executions),
            ("current_agents", agents),
            ("storage_reserved_bytes", storage),
        ];
        Self {
            parts: parts.map(|(name, read)| (name, or_unread(name, read))),
        }
    }

    /// Write the tenant's numbers into its answer, `null` for one unread.
    pub(crate) fn show(&self, tenant: &TenantId, body: &mut Value) {
        for (name, used) in &self.parts {
            body[*name] = json!(used.as_ref().and_then(|used| used.get(tenant)));
        }
    }
}

/// The tenant's model use as it is answered, `null` when it is unread.
pub(crate) async fn model_use_of(uses: &dyn TenantUse, tenant: &TenantId) -> Value {
    match or_unread("model_use", uses.model_use(tenant).await) {
        Some(used) => json!({
            "tokens": used.tokens,
            "calls": used.calls,
            "since": used.since,
            "window_days": RateLimitBucket::Monthly.window_seconds() / 86_400,
        }),
        None => Value::Null,
    }
}

pub(crate) async fn tenant_storage_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
) -> Response {
    let (tenant, _, uses) = match tenant_named(&state, identity.as_ref(), slug).await {
        Ok(named) => named,
        Err(refusal) => return *refusal,
    };
    let volumes = match uses.volumes(&tenant.slug).await {
        Ok(volumes) => volumes,
        Err(e) => return store_failed("The tenant's volumes could not be read.", e),
    };
    let measured: Vec<VolumeId> = volumes
        .iter()
        .filter(|volume| volume.measurable)
        .map(|volume| volume.id)
        .take(MAX_MEASURED)
        .collect();
    let mut sizes = stream::iter(measured)
        .map(|volume| {
            let uses = uses.clone();
            async move { uses.volume_bytes(volume).await }
        })
        .buffer_unordered(MEASURED_AT_ONCE);
    let until = tokio::time::Instant::now() + MEASURING;
    let (mut read, mut bytes) = (0_usize, 0_u64);
    while let Ok(Some(size)) = tokio::time::timeout_at(until, sizes.next()).await {
        if let Some(size) = or_unread("volume", size) {
            read += 1;
            bytes = bytes.saturating_add(size);
        }
    }
    no_store(json!({
        "volumes": volumes.len(),
        "unread": volumes.len() - read,
        "used_bytes": (read > 0 || volumes.is_empty()).then_some(bytes),
    }))
}

/// The tenant a request for some of its rows names, the store to read them
/// from, and the page asked for: its limit and its offset.
async fn rows_of(
    state: &AdminTenantsState,
    identity: Option<&Extension<UserIdentity>>,
    slug: String,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<(Tenant, Arc<dyn TenantUse>, i64, i64), Box<Response>> {
    let (tenant, _, uses) = tenant_named(state, identity, slug).await?;
    let (limit, offset) = page_of(params, DEFAULT_ROWS, MAX_ROWS)?;
    // Both are bounded far below i64's range.
    Ok((tenant, uses, limit as i64, offset as i64))
}

fn rows<T: serde::Serialize>(read: anyhow::Result<Vec<T>>, failed: &str) -> Response {
    match read {
        Ok(rows) => no_store(json!(rows)),
        Err(e) => store_failed(failed, e),
    }
}

pub(crate) async fn tenant_users_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    match rows_of(&state, identity.as_ref(), slug, params).await {
        Ok((tenant, uses, limit, offset)) => rows(
            uses.users(&tenant, limit, offset).await,
            "The tenant's users could not be read.",
        ),
        Err(refusal) => *refusal,
    }
}

pub(crate) async fn tenant_agents_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    match rows_of(&state, identity.as_ref(), slug, params).await {
        Ok((tenant, uses, limit, offset)) => rows(
            uses.agents(&tenant.slug, limit, offset).await,
            "The tenant's agents could not be read.",
        ),
        Err(refusal) => *refusal,
    }
}

pub(crate) async fn tenant_executions_handler(
    State(state): State<AdminTenantsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(slug): Path<String>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    match rows_of(&state, identity.as_ref(), slug, params).await {
        Ok((tenant, uses, limit, offset)) => rows(
            uses.runs(&tenant.slug, limit, offset).await,
            "The tenant's executions could not be read.",
        ),
        Err(refusal) => *refusal,
    }
}
