// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Webhook sources (ADR-157 D4): register a tenant's signed sender, keep its
//! secret in the tenant's own secret store, and verify deliveries with it.
//! The secret has versions (ADR-068 D3): after a rotation the one before
//! verifies for the hours its person names, [`OLD_SECRET_GRACE_HOURS`] when
//! they name none.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::registration_authority::holds_registration_authority;
use crate::application::vault_delete_outbox::LATE_WRITE;
use crate::application::workspace_suspension::{Suspension, Suspensions};
use crate::domain::iam::UserIdentity;
use crate::domain::repository::RepositoryError;
use crate::domain::schedule::ScheduleOwner;
use crate::domain::secrets::{AccessContext, SecretPath, SecretsError, SensitiveString};
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::{MembershipRepository, TeamRepository};
use crate::domain::webhook_source::{WebhookSource, WebhookSourceRepository, WebhookSourceSpec};
use crate::infrastructure::secrets_manager::SecretsManager;
use crate::presentation::webhook_guard::{ActiveSecret, WebhookSecretProvider};

/// The current secret.
const SECRET_FIELD: &str = "secret";
/// Its version; a secret stored without one is version 1.
const VERSION_FIELD: &str = "version";
/// The earlier secrets that still verify, as JSON ([`OldSecret`]).
const OLD_SECRETS_FIELD: &str = "old_secrets";

/// How long the secret before still verifies after a rotation that names no
/// hours (ADR-068 D3): the time its person has to set the new one at the
/// sender.
pub const OLD_SECRET_GRACE_HOURS: u32 = 24;

/// The most hours a rotation may name: a week, enough for a sender somebody
/// else looks after, and still an end to a secret that was replaced.
pub const MAX_OLD_SECRET_GRACE_HOURS: u32 = 7 * 24;

/// How many secrets of one source verify at a time, the current one among
/// them (ADR-068 D3).
const MAX_ACTIVE_SECRETS: usize = 3;

/// How often a change reads the secrets again when another orchestrator
/// process has changed them since.
const CHANGE_ATTEMPTS: usize = 5;

/// The sentence a caller who may not change a source is refused with.
pub const NOT_YOURS_REFUSAL: &str = "Only the source's owner, or the team's owner or an admin, can change this webhook source; a delivery it verifies runs as its owner.";

/// The refusal of a delivery to a source whose team is gone.
pub const WORKSPACE_GONE_REFUSAL: &str =
    "the workspace this webhook source belongs to no longer exists";

/// The refusal of a delivery while its owner's membership cannot be read.
pub const MEMBERSHIP_UNREAD_REFUSAL: &str =
    "the owner's membership of the webhook source's workspace could not be read";

#[derive(Debug, thiserror::Error)]
pub enum WebhookSourceError {
    #[error("the webhook source is not valid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("no webhook source named {0}")]
    NotFound(String),
    /// The source was registered, changed or deleted by another request
    /// since this one read it.
    #[error("the webhook source {0} was changed at the same moment; nothing was changed by this request, so read it again")]
    ChangedMeanwhile(String),
    /// The caller is neither the source's owner nor an active owner or
    /// admin of the team (aegis-architecture ITEM-214).
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Repository(#[from] RepositoryError),
}

/// What a rotation does with the secrets before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldSecrets {
    /// The current one verifies for these hours more, and those before it no
    /// longer than that, nor than the end they already have.
    KeepFor(GraceHours),
    /// None verifies any more.
    End,
}

/// A number of hours from 1 to [`MAX_OLD_SECRET_GRACE_HOURS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraceHours(u32);

impl OldSecrets {
    /// Keep them for `hours`, or end them with 0; `None` above
    /// [`MAX_OLD_SECRET_GRACE_HOURS`].
    pub fn for_hours(hours: u32) -> Option<Self> {
        match hours {
            0 => Some(Self::End),
            1..=MAX_OLD_SECRET_GRACE_HOURS => Some(Self::KeepFor(GraceHours(hours))),
            _ => None,
        }
    }
}

impl Default for OldSecrets {
    fn default() -> Self {
        Self::KeepFor(GraceHours(OLD_SECRET_GRACE_HOURS))
    }
}

/// A new secret, answered once to the person who asked for it.
pub struct RotatedSecret {
    pub secret: String,
    /// What a sender may name as `;keyid=` beside its signature.
    pub version: u32,
    /// Until when the secret before still verifies; `None` when it does not.
    pub old_works_until: Option<DateTime<Utc>>,
}

/// Without the secret, so none reaches a log.
impl std::fmt::Debug for RotatedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotatedSecret")
            .field("version", &self.version)
            .field("old_works_until", &self.old_works_until)
            .finish_non_exhaustive()
    }
}

/// An earlier secret that verifies until its end.
#[derive(Clone, Serialize, Deserialize)]
struct OldSecret {
    version: u32,
    secret: String,
    until: DateTime<Utc>,
}

/// A source's secrets as they are stored.
struct StoredSecrets {
    current: String,
    version: u32,
    /// The latest first.
    old: Vec<OldSecret>,
}

impl StoredSecrets {
    /// `None` without a current secret. Old ones that cannot be read verify
    /// nothing.
    fn from_fields(fields: &HashMap<String, SensitiveString>) -> Option<Self> {
        Some(Self {
            current: fields.get(SECRET_FIELD)?.expose().to_string(),
            version: fields
                .get(VERSION_FIELD)
                .and_then(|v| v.expose().parse().ok())
                .unwrap_or(1),
            old: fields
                .get(OLD_SECRETS_FIELD)
                .and_then(|v| serde_json::from_str(v.expose()).ok())
                .unwrap_or_default(),
        })
    }

    fn into_fields(self) -> Result<HashMap<String, SensitiveString>, serde_json::Error> {
        let old = serde_json::to_string(&self.old)?;
        Ok(HashMap::from([
            (SECRET_FIELD.to_string(), SensitiveString::new(self.current)),
            (
                VERSION_FIELD.to_string(),
                SensitiveString::new(self.version.to_string()),
            ),
            (OLD_SECRETS_FIELD.to_string(), SensitiveString::new(old)),
        ]))
    }

    /// Those that verify at `now_unix`, the current one first.
    fn active(self, now_unix: i64) -> Vec<ActiveSecret> {
        let current = ActiveSecret {
            version: self.version,
            secret: self.current.into_bytes(),
        };
        let old = self
            .old
            .into_iter()
            .filter(|o| now_unix < o.until.timestamp())
            .map(|o| ActiveSecret {
                version: o.version,
                secret: o.secret.into_bytes(),
            });
        std::iter::once(current).chain(old).collect()
    }
}

pub struct WebhookSourceService {
    repo: Arc<dyn WebhookSourceRepository>,
    secrets: Arc<SecretsManager>,
    /// The teams and memberships, for whether a caller is an active owner
    /// or admin of a team's workspace; without them only a source's owner
    /// changes it.
    teams: Option<Arc<dyn TeamRepository>>,
    memberships: Option<Arc<dyn MembershipRepository>>,
    /// Where a workspace's suspension is read; without it none is suspended.
    suspensions: Option<Suspensions>,
}

/// Where a source's secret lives: `webhooks/<name>/<secret_id>` in the
/// tenant's own store (a team's under its `teams/<tenant>/`, a person's
/// under `users/<tenant>/`). Without an id, of a source stored before
/// migration 183: `webhooks/<name>`.
pub fn secret_path(tenant: &TenantId, name: &str, secret_id: Option<Uuid>) -> SecretPath {
    let place = match secret_id {
        Some(id) => format!("webhooks/{name}/{id}"),
        None => format!("webhooks/{name}"),
    };
    let inner = if tenant.as_str().starts_with("u-") {
        format!("users/{}/{place}", tenant.as_str())
    } else {
        place
    };
    SecretPath::for_tenant(tenant.clone(), "kv", inner)
}

fn not_stored(name: &str) -> WebhookSourceError {
    WebhookSourceError::Unavailable(format!("the secret of {name} could not be stored"))
}

fn new_secret() -> String {
    use rand_core::{OsRng, RngCore};
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

impl WebhookSourceService {
    pub fn new(repo: Arc<dyn WebhookSourceRepository>, secrets: Arc<SecretsManager>) -> Self {
        Self {
            repo,
            secrets,
            teams: None,
            memberships: None,
            suspensions: None,
        }
    }

    /// Start nothing in a suspended workspace.
    pub fn with_suspensions(mut self, suspensions: Suspensions) -> Self {
        self.suspensions = Some(suspensions);
        self
    }

    /// The suspension of `tenant` now: while it holds, no delivery to its
    /// sources starts anything.
    pub async fn suspension(
        &self,
        tenant: &TenantId,
    ) -> Result<Option<Suspension>, RepositoryError> {
        match &self.suspensions {
            Some(suspensions) => suspensions.of(tenant).await,
            None => Ok(None),
        }
    }

    /// Wire the team store, so an active owner or admin of a team may
    /// change any of the team's sources, not only their own.
    pub fn with_teams(
        mut self,
        teams: Arc<dyn TeamRepository>,
        memberships: Arc<dyn MembershipRepository>,
    ) -> Self {
        self.teams = Some(teams);
        self.memberships = Some(memberships);
        self
    }

    /// Refuse `caller` unless they own `source` or hold `tenant`'s
    /// authority: their own personal workspace, or a team's in which they
    /// are an active owner or admin. A delivery the source verifies starts
    /// its workflow as its owner, so whoever holds its secret, or chooses
    /// its workflow and inputs, acts as that person (aegis-architecture
    /// ITEM-214; the team-secret rule of ITEM-40). Memberships that cannot
    /// be read admit only the owner.
    async fn may_change(
        &self,
        tenant: &TenantId,
        source: &WebhookSource,
        caller: &UserIdentity,
    ) -> Result<(), WebhookSourceError> {
        if !caller.sub.is_empty() && source.owner.sub == caller.sub {
            return Ok(());
        }
        if holds_registration_authority(
            self.teams.as_deref(),
            self.memberships.as_deref(),
            &caller.sub,
            tenant,
        )
        .await
        {
            return Ok(());
        }
        Err(WebhookSourceError::Forbidden(NOT_YOURS_REFUSAL.to_string()))
    }

    /// Why a delivery to `source` may not start anything now: its workspace
    /// is a team's and its owner is no longer an active member of that team
    /// (the sentence a schedule's fire is refused with); `None` while it may.
    /// A delivery runs as the source's owner, so a person removed from a team
    /// starts nothing more in it through their sources, as through their
    /// schedules (aegis-architecture ITEM-329; ADR-139's Update of
    /// 2026-12-17, N26 (b)). A source outside a team's workspace, and every
    /// source on a node without teams, may act. A membership or team that
    /// cannot be read refuses, and so does a team that is gone.
    pub async fn owner_left(&self, source: &WebhookSource) -> Option<String> {
        let (teams, memberships) = match (&self.teams, &self.memberships) {
            (Some(teams), Some(memberships)) => (teams, memberships),
            _ => return None,
        };
        let team = match teams.find_by_tenant_id(&source.tenant_id).await {
            Ok(Some(team)) => team,
            Ok(None) => {
                return crate::domain::team::TeamSlug::parse(source.tenant_id.as_str())
                    .is_ok()
                    .then(|| WORKSPACE_GONE_REFUSAL.to_string());
            }
            Err(e) => {
                tracing::error!(source = %source.name, error = %e, "a webhook source's team could not be read");
                return Some(MEMBERSHIP_UNREAD_REFUSAL.to_string());
            }
        };
        match memberships
            .is_active_member(&source.owner.sub, &team.id)
            .await
        {
            Ok(true) => None,
            Ok(false) => Some(crate::application::schedule_service::owner_left_refusal(
                &team.display_name,
            )),
            Err(e) => {
                tracing::error!(source = %source.name, error = %e, "a webhook source owner's membership could not be read");
                Some(MEMBERSHIP_UNREAD_REFUSAL.to_string())
            }
        }
    }

    /// Register or update `name` for `tenant`, owned by `owner`. A new source
    /// gets a generated secret, answered here once and never again. An update
    /// is refused unless `owner` may change the source as it stands; it keeps
    /// the secret of a source `owner` owns already. An update that makes
    /// `owner` its new owner makes a new secret, answered once as well, and
    /// the old one stops verifying: whoever holds a source's secret starts
    /// runs as its owner (aegis-architecture ITEM-329).
    pub async fn register(
        &self,
        tenant: &TenantId,
        name: &str,
        spec: WebhookSourceSpec,
        owner: &UserIdentity,
    ) -> Result<(WebhookSource, Option<String>), WebhookSourceError> {
        let problems = spec.problems(name);
        if !problems.is_empty() {
            return Err(WebhookSourceError::Invalid(problems));
        }
        let projection = ScheduleOwner::from_identity(owner)
            .map_err(|e| WebhookSourceError::Invalid(vec![e]))?;
        let existing = self.repo.get(tenant, name).await?;
        if let Some(source) = &existing {
            self.may_change(tenant, source, owner).await?;
        }
        let kept = existing
            .as_ref()
            .filter(|source| source.owner.sub == projection.sub);
        let (secret_id, secret) = match kept {
            Some(source) => (source.secret_id, None),
            None => {
                // A new place, stored before the row names it: the owner and
                // the secret then change together. Until then its delete is
                // owed, late enough for a write the vault makes late.
                let id = Uuid::new_v4();
                let due = Utc::now() + Duration::seconds(LATE_WRITE.as_secs() as i64);
                self.repo.prepare_secret(tenant, name, id, due).await?;
                let first = self.only_version(tenant, name, Some(id), 1).await?;
                (Some(id), Some(first.secret))
            }
        };
        let source = WebhookSource {
            tenant_id: tenant.clone(),
            name: name.to_string(),
            spec,
            owner: projection,
            created_by: owner.sub.clone(),
            created_at: existing.as_ref().map_or_else(Utc::now, |s| s.created_at),
            secret_id,
        };
        if !self.repo.save(&source, existing.as_ref()).await? {
            return Err(WebhookSourceError::ChangedMeanwhile(name.to_string()));
        }
        Ok((source, secret))
    }

    /// A new secret for `name`, answered once to `caller`, who must be
    /// allowed to change the source. The one before verifies until the time
    /// answered with it, or no longer, as `old` says. When the source was
    /// registered anew or got a new owner meanwhile, the secret is not the
    /// source's, and is not answered.
    pub async fn rotate_secret(
        &self,
        tenant: &TenantId,
        name: &str,
        caller: &UserIdentity,
        old: OldSecrets,
    ) -> Result<RotatedSecret, WebhookSourceError> {
        let source = self.get(tenant, name).await?;
        self.may_change(tenant, &source, caller).await?;
        let rotated = self
            .new_version(tenant, name, source.secret_id, old)
            .await?;
        if self.get(tenant, name).await?.secret_id != source.secret_id {
            return Err(WebhookSourceError::ChangedMeanwhile(name.to_string()));
        }
        Ok(rotated)
    }

    /// End every secret of `name` but the current one now, for a `caller`
    /// allowed to change the source.
    pub async fn end_old_secrets(
        &self,
        tenant: &TenantId,
        name: &str,
        caller: &UserIdentity,
    ) -> Result<(), WebhookSourceError> {
        let source = self.get(tenant, name).await?;
        self.may_change(tenant, &source, caller).await?;
        let id = source.secret_id;
        for _ in 0..CHANGE_ATTEMPTS {
            let Some((mut stored, read_at)) = self.stored_secrets(tenant, name, id).await? else {
                return Ok(());
            };
            if stored.old.is_empty() {
                return Ok(());
            }
            stored.old.clear();
            if self
                .replace_secrets(tenant, name, id, stored, read_at)
                .await?
            {
                return Ok(());
            }
        }
        Err(WebhookSourceError::ChangedMeanwhile(name.to_string()))
    }

    /// Generate and store the next version of the secret kept at `name`'s
    /// place `id`.
    async fn new_version(
        &self,
        tenant: &TenantId,
        name: &str,
        id: Option<Uuid>,
        old: OldSecrets,
    ) -> Result<RotatedSecret, WebhookSourceError> {
        let OldSecrets::KeepFor(GraceHours(hours)) = old else {
            // What is ended need not be read first, nor waited for.
            let version = match self.stored_secrets(tenant, name, id).await {
                Ok(Some((stored, _))) => stored.version.saturating_add(1),
                _ => 1,
            };
            return self.only_version(tenant, name, id, version).await;
        };
        for _ in 0..CHANGE_ATTEMPTS {
            let Some((stored, read_at)) = self.stored_secrets(tenant, name, id).await? else {
                return self.only_version(tenant, name, id, 1).await;
            };
            let now = Utc::now();
            let until = now + Duration::hours(i64::from(hours));
            let version = stored.version.saturating_add(1);
            let mut kept = vec![OldSecret {
                version: stored.version,
                secret: stored.current,
                until,
            }];
            let earlier = stored.old.into_iter().filter(|o| o.until > now);
            kept.extend(earlier.map(|o| OldSecret {
                until: o.until.min(until),
                ..o
            }));
            kept.truncate(MAX_ACTIVE_SECRETS - 1);
            let secret = new_secret();
            let next = StoredSecrets {
                current: secret.clone(),
                version,
                old: kept,
            };
            if self
                .replace_secrets(tenant, name, id, next, read_at)
                .await?
            {
                return Ok(RotatedSecret {
                    secret,
                    version,
                    old_works_until: Some(until),
                });
            }
        }
        Err(WebhookSourceError::ChangedMeanwhile(name.to_string()))
    }

    /// Store a new secret as the only one at `name`'s place `id`, over
    /// whatever is there.
    async fn only_version(
        &self,
        tenant: &TenantId,
        name: &str,
        id: Option<Uuid>,
        version: u32,
    ) -> Result<RotatedSecret, WebhookSourceError> {
        let secret = new_secret();
        let only = StoredSecrets {
            current: secret.clone(),
            version,
            old: Vec::new(),
        };
        let at = secret_path(tenant, name, id);
        self.secrets
            .write_secret(
                &at.effective_mount(),
                at.path(),
                only.into_fields().map_err(|_| not_stored(name))?,
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await
            .map_err(|_| not_stored(name))?;
        Ok(RotatedSecret {
            secret,
            version,
            old_works_until: None,
        })
    }

    /// The secrets at `name`'s place `id` as they are stored now, never from
    /// the read cache, and the store's version they were read at; `None`
    /// when there are none.
    async fn stored_secrets(
        &self,
        tenant: &TenantId,
        name: &str,
        id: Option<Uuid>,
    ) -> Result<Option<(StoredSecrets, u64)>, WebhookSourceError> {
        let at = secret_path(tenant, name, id);
        match self
            .secrets
            .read_secret_versioned(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await
        {
            Ok(read) => {
                Ok(StoredSecrets::from_fields(&read.values).map(|stored| (stored, read.version)))
            }
            Err(SecretsError::SecretNotFound { .. }) => Ok(None),
            Err(_) => Err(WebhookSourceError::Unavailable(format!(
                "the secret of {name} could not be read, so nothing was changed"
            ))),
        }
    }

    /// Store `secrets` at `name`'s place `id` over the version `read_at`;
    /// false, and nothing stored, when another process has written since.
    async fn replace_secrets(
        &self,
        tenant: &TenantId,
        name: &str,
        id: Option<Uuid>,
        secrets: StoredSecrets,
        read_at: u64,
    ) -> Result<bool, WebhookSourceError> {
        let at = secret_path(tenant, name, id);
        self.secrets
            .write_secret_if_version(
                &at.effective_mount(),
                at.path(),
                secrets.into_fields().map_err(|_| not_stored(name))?,
                read_at,
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await
            .map_err(|_| not_stored(name))
    }

    pub async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<WebhookSource, WebhookSourceError> {
        self.repo
            .get(tenant, name)
            .await?
            .ok_or_else(|| WebhookSourceError::NotFound(name.to_string()))
    }

    pub async fn list(&self, tenant: &TenantId) -> Result<Vec<WebhookSource>, WebhookSourceError> {
        Ok(self.repo.list(tenant).await?)
    }

    /// Delete `name` and its secret, for a `caller` allowed to change it.
    pub async fn delete(
        &self,
        tenant: &TenantId,
        name: &str,
        caller: &UserIdentity,
    ) -> Result<(), WebhookSourceError> {
        let source = self.get(tenant, name).await?;
        self.may_change(tenant, &source, caller).await?;
        if !self.repo.delete(&source).await? {
            return Err(WebhookSourceError::ChangedMeanwhile(name.to_string()));
        }
        let at = secret_path(tenant, name, source.secret_id);
        let _ = self
            .secrets
            .delete_secret(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await;
        Ok(())
    }

    /// Every tenant that registered `name`.
    pub async fn tenants_for(&self, name: &str) -> Vec<TenantId> {
        self.repo.tenants_for(name).await.unwrap_or_default()
    }

    /// The source `name` as a delivery to it is verified. It is read at each
    /// delivery, so a new owner's secret counts on every node at once.
    async fn source_to_verify(&self, tenant: &TenantId, name: &str) -> Option<WebhookSource> {
        match self.repo.get(tenant, name).await {
            Ok(source) => source,
            Err(e) => {
                tracing::error!(source = %name, error = %e, "a webhook source could not be read");
                None
            }
        }
    }

    /// The secrets kept at the place `source` names that verify at
    /// `now_unix`.
    async fn secrets_of(&self, source: &WebhookSource, now_unix: i64) -> Vec<ActiveSecret> {
        let at = secret_path(&source.tenant_id, &source.name, source.secret_id);
        self.secrets
            .read_secret(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await
            .ok()
            .and_then(|fields| StoredSecrets::from_fields(&fields))
            .map(|stored| stored.active(now_unix))
            .unwrap_or_default()
    }
}

#[async_trait]
impl WebhookSecretProvider for WebhookSourceService {
    async fn active_secrets(
        &self,
        tenant_id: &TenantId,
        source_name: &str,
        now_unix: i64,
    ) -> Vec<ActiveSecret> {
        match self.source_to_verify(tenant_id, source_name).await {
            Some(source) => self.secrets_of(&source, now_unix).await,
            None => Vec::new(),
        }
    }

    /// The source's own signed-timestamp setting (aegis-architecture
    /// ITEM-14). A registry that cannot answer fails closed: a source that
    /// turned timestamps on must not verify a body-only signature because
    /// its setting could not be read.
    async fn requires_timestamp(&self, tenant_id: &TenantId, source_name: &str) -> bool {
        match self.repo.get(tenant_id, source_name).await {
            Ok(Some(source)) => source.spec.signed_timestamp,
            Ok(None) => false,
            Err(_) => true,
        }
    }
}

/// The sources one delivery is verified against. It remembers which secrets
/// of each were read, so that the delivery runs only as the owner they were
/// made for, a new owner always comes with a new one, and only while the one
/// that verified it is stored.
pub struct DeliverySources<'a> {
    sources: &'a WebhookSourceService,
    /// What was read, by tenant and source name.
    read: Mutex<HashMap<(String, String), ReadSecrets>>,
}

/// The place a source's secrets were read at, and those that verified then.
struct ReadSecrets {
    secret_id: Option<Uuid>,
    active: Vec<ActiveSecret>,
}

impl<'a> DeliverySources<'a> {
    pub fn new(sources: &'a WebhookSourceService) -> Self {
        Self {
            sources,
            read: Mutex::new(HashMap::new()),
        }
    }

    /// The source a verified delivery starts its run from, read now with its
    /// owner. `key_version` is the version of the secret that verified the
    /// delivery. Refused when that secret is no longer one of the source's
    /// in the store, which is asked itself, not the read cache.
    pub async fn verified(
        &self,
        tenant: &TenantId,
        name: &str,
        key_version: u32,
    ) -> Result<WebhookSource, WebhookSourceError> {
        let changed = || WebhookSourceError::ChangedMeanwhile(name.to_string());
        let source = self.sources.get(tenant, name).await?;
        let key = (tenant.as_str().to_string(), name.to_string());
        let used = self
            .read
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .filter(|read| read.secret_id == source.secret_id)
            .and_then(|read| read.active.iter().find(|a| a.version == key_version))
            .map(|active| active.secret.clone())
            .ok_or_else(changed)?;
        let (stored, _) = self
            .sources
            .stored_secrets(tenant, name, source.secret_id)
            .await?
            .ok_or_else(changed)?;
        let active = stored.active(Utc::now().timestamp());
        if !active.iter().any(|a| a.secret == used) {
            return Err(changed());
        }
        Ok(source)
    }
}

#[async_trait]
impl WebhookSecretProvider for DeliverySources<'_> {
    async fn active_secrets(
        &self,
        tenant_id: &TenantId,
        source_name: &str,
        now_unix: i64,
    ) -> Vec<ActiveSecret> {
        let Some(source) = self.sources.source_to_verify(tenant_id, source_name).await else {
            return Vec::new();
        };
        let active = self.sources.secrets_of(&source, now_unix).await;
        let key = (tenant_id.as_str().to_string(), source_name.to_string());
        let read = ReadSecrets {
            secret_id: source.secret_id,
            active: active.clone(),
        };
        self.read
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, read);
        active
    }

    async fn requires_timestamp(&self, tenant_id: &TenantId, source_name: &str) -> bool {
        self.sources
            .requires_timestamp(tenant_id, source_name)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sources_secret_is_in_its_tenants_own_store() {
        let team = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let at = secret_path(&team, "aegis-temporal-worker", None);
        assert_eq!(at.effective_mount(), "tenant-zaru-consumer/kv");
        assert_eq!(
            at.path(),
            "teams/t-465fa94f-36a6-464b-b82d-88f2bc07b03e/webhooks/aegis-temporal-worker"
        );
        let id = Uuid::new_v4();
        let person = TenantId::new("u-d7f8170035d349b6b237c391ccc19035").unwrap();
        for (tenant, root) in [(&team, "teams"), (&person, "users")] {
            let at = secret_path(tenant, "gh", Some(id));
            assert_eq!(at.effective_mount(), "tenant-zaru-consumer/kv");
            assert_eq!(
                at.path(),
                format!("{root}/{}/webhooks/gh/{id}", tenant.as_str())
            );
        }
        assert_eq!(new_secret().len(), 64);
        assert_ne!(new_secret(), new_secret());
    }
}
