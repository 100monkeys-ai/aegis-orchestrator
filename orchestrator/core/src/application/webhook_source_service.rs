// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Webhook sources (ADR-157 D4): register a tenant's signed sender, keep its
//! secret in the tenant's own secret store, and verify deliveries with it.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::application::registration_authority::holds_registration_authority;
use crate::domain::iam::UserIdentity;
use crate::domain::repository::RepositoryError;
use crate::domain::schedule::ScheduleOwner;
use crate::domain::secrets::{AccessContext, SecretPath, SensitiveString};
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::{MembershipRepository, TeamRepository};
use crate::domain::webhook_source::{WebhookSource, WebhookSourceRepository, WebhookSourceSpec};
use crate::infrastructure::secrets_manager::SecretsManager;
use crate::presentation::webhook_guard::WebhookSecretProvider;

const SECRET_FIELD: &str = "secret";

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
    /// The caller is neither the source's owner nor an active owner or
    /// admin of the team (aegis-architecture ITEM-214).
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Repository(#[from] RepositoryError),
}

pub struct WebhookSourceService {
    repo: Arc<dyn WebhookSourceRepository>,
    secrets: Arc<SecretsManager>,
    /// The teams and memberships, for whether a caller is an active owner
    /// or admin of a team's workspace; without them only a source's owner
    /// changes it.
    teams: Option<Arc<dyn TeamRepository>>,
    memberships: Option<Arc<dyn MembershipRepository>>,
}

/// Where a source's secret lives: `webhooks/<name>` in the tenant's own
/// store (a team's under its `teams/<tenant>/`, a person's under
/// `users/<tenant>/`).
pub fn secret_path(tenant: &TenantId, name: &str) -> SecretPath {
    let inner = if tenant.as_str().starts_with("u-") {
        format!("users/{}/webhooks/{name}", tenant.as_str())
    } else {
        format!("webhooks/{name}")
    };
    SecretPath::for_tenant(tenant.clone(), "kv", inner)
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
        // Stored before the owner changes, so the old secret never verifies a
        // delivery that runs as the new owner.
        let keeps_owner = existing.is_some_and(|source| source.owner.sub == projection.sub);
        let secret = if keeps_owner {
            None
        } else {
            Some(self.store_secret(tenant, name).await?)
        };
        let saved = self
            .repo
            .save(tenant, name, &spec, &projection, &owner.sub)
            .await?;
        Ok((saved, secret))
    }

    /// A new secret for `name`, answered once to `caller`, who must be
    /// allowed to change the source; the old one stops verifying.
    pub async fn rotate_secret(
        &self,
        tenant: &TenantId,
        name: &str,
        caller: &UserIdentity,
    ) -> Result<String, WebhookSourceError> {
        let source = self.get(tenant, name).await?;
        self.may_change(tenant, &source, caller).await?;
        self.store_secret(tenant, name).await
    }

    async fn store_secret(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<String, WebhookSourceError> {
        let secret = new_secret();
        let at = secret_path(tenant, name);
        self.secrets
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([(
                    SECRET_FIELD.to_string(),
                    SensitiveString::new(secret.clone()),
                )]),
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await
            .map_err(|_| {
                WebhookSourceError::Unavailable(format!("the secret of {name} could not be stored"))
            })?;
        Ok(secret)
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
        if !self.repo.delete(tenant, name).await? {
            return Err(WebhookSourceError::NotFound(name.to_string()));
        }
        let at = secret_path(tenant, name);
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
}

#[async_trait]
impl WebhookSecretProvider for WebhookSourceService {
    async fn get_secret(&self, tenant_id: &TenantId, source_name: &str) -> Option<Vec<u8>> {
        let at = secret_path(tenant_id, source_name);
        let fields = self
            .secrets
            .read_secret(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("aegis-webhook-sources"),
            )
            .await
            .ok()?;
        fields
            .get(SECRET_FIELD)
            .map(|s| s.expose().as_bytes().to_vec())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sources_secret_is_in_its_tenants_own_store() {
        let team = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let at = secret_path(&team, "aegis-temporal-worker");
        assert_eq!(at.effective_mount(), "tenant-zaru-consumer/kv");
        assert_eq!(
            at.path(),
            "teams/t-465fa94f-36a6-464b-b82d-88f2bc07b03e/webhooks/aegis-temporal-worker"
        );
        assert_eq!(new_secret().len(), 64);
        assert_ne!(new_secret(), new_secret());
    }
}
