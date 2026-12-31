// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider states (ADR-157 D11): register, version, read and archive a
//! tenant's declared provider objects. Planning and applying are workflow
//! steps (`provider_state_plan`, `provider_state_apply`), because each is a
//! provider tool call made as the run's person with the binding the run
//! chose; this service owns the resource.

use std::sync::Arc;

use crate::domain::platform_values::{self, PlatformValues};
use crate::domain::provider_registration::{
    ProviderCall, ProviderRegistration, ProviderRegistrationRepository, ProviderRegistrationSpec,
};
use crate::domain::provider_state::{
    ProviderState, ProviderStateManifest, ProviderStateRepository,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

#[derive(Debug, thiserror::Error)]
pub enum ProviderStateError {
    #[error("the provider state is not valid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Forbidden(String),
    /// This orchestrator lacks what the state needs, such as the platform
    /// CA a `((platform.NAME))` is read from.
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Repository(#[from] RepositoryError),
}

/// What a person who is no owner or admin of a team is told when they name a
/// provider that is not the platform's: the same whether or not the team has
/// one of that name (DEC-159 c3).
pub const TEAM_PROVIDERS_REFUSED: &str =
    "Only an owner or admin of the team can see its providers.";

/// What stands beside a list that leaves a team's own providers out: it is
/// said whether or not there are any.
pub const TEAM_PROVIDERS_NOTE: &str =
    "These are the platform's providers. A team's own providers are shown only to its owners and admins.";

pub struct ProviderStateService {
    repo: Arc<dyn ProviderStateRepository>,
    registrations: Arc<dyn ProviderRegistrationRepository>,
    /// The platform's public values a state names as `((platform.NAME))`
    /// (AEGIS ADR-171): none without `spec.platform`, and a state that names
    /// one is then refused.
    platform: PlatformValues,
}

impl ProviderStateService {
    pub fn new(
        repo: Arc<dyn ProviderStateRepository>,
        registrations: Arc<dyn ProviderRegistrationRepository>,
    ) -> Self {
        Self {
            repo,
            registrations,
            platform: PlatformValues::default(),
        }
    }

    /// The platform's public values, for `((platform.NAME))`.
    pub fn with_platform_values(mut self, platform: PlatformValues) -> Self {
        self.platform = platform;
        self
    }

    /// Parse `yaml` and validate it against the registration its
    /// `spec.provider` names in `tenant`'s workspace.
    async fn parse(
        &self,
        tenant: &TenantId,
        yaml: &str,
    ) -> Result<ProviderStateManifest, ProviderStateError> {
        let manifest = ProviderStateManifest::from_yaml(yaml)
            .map_err(|e| ProviderStateError::Invalid(vec![e]))?;
        let provider = self
            .registrations
            .get(tenant, &manifest.spec.provider)
            .await?;
        let problems = manifest.problems(provider.as_ref().map(|r| &r.spec));
        if problems.is_empty() {
            Ok(manifest)
        } else {
            Err(ProviderStateError::Invalid(problems))
        }
    }

    /// Every problem with a manifest in `tenant`'s workspace, or none.
    pub async fn validate(&self, tenant: &TenantId, yaml: &str) -> Vec<String> {
        match self.parse(tenant, yaml).await {
            Ok(_) => Vec::new(),
            Err(ProviderStateError::Invalid(p)) => p,
            Err(e) => vec![e.to_string()],
        }
    }

    /// Store a manifest as the next active version of its name.
    pub async fn register(
        &self,
        tenant: &TenantId,
        yaml: &str,
        actor: &str,
    ) -> Result<ProviderState, ProviderStateError> {
        let manifest = self.parse(tenant, yaml).await?;
        Ok(self
            .repo
            .save_version(tenant, yaml, &manifest, actor)
            .await?)
    }

    pub async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<ProviderState, ProviderStateError> {
        self.repo
            .get_active(tenant, name)
            .await?
            .ok_or_else(|| ProviderStateError::NotFound(format!("no provider state named {name}")))
    }

    pub async fn list(&self, tenant: &TenantId) -> Result<Vec<ProviderState>, ProviderStateError> {
        Ok(self.repo.list_active(tenant).await?)
    }

    pub async fn archive(&self, tenant: &TenantId, name: &str) -> Result<(), ProviderStateError> {
        if self.repo.archive(tenant, name).await? {
            Ok(())
        } else {
            Err(ProviderStateError::NotFound(format!(
                "no provider state named {name}"
            )))
        }
    }

    /// The server and the calls of a plan (`check`) or an apply of `state`,
    /// each kind resolved through the registration as it stands now, with
    /// every `((platform.NAME))` replaced by its value. A state that no
    /// longer validates against it is refused, and so is one naming a
    /// platform value this orchestrator does not have.
    pub async fn calls(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
        check: bool,
    ) -> Result<(String, Vec<(String, ProviderCall)>), ProviderStateError> {
        let name = &state.manifest.spec.provider;
        let provider = self.registrations.get(tenant, name).await?;
        let problems = state.manifest.problems(provider.as_ref().map(|r| &r.spec));
        let provider = match provider {
            Some(provider) if problems.is_empty() => provider,
            _ => return Err(ProviderStateError::Invalid(problems)),
        };
        let resources = &state.manifest.spec.resources;
        if let Some(reason) = self.platform.unavailable(&platform_values::used(resources)) {
            return Err(ProviderStateError::Unavailable(reason));
        }
        let mut manifest = state.manifest.clone();
        manifest.spec.resources = resources
            .iter()
            .map(|r| platform_values::render(r, &self.platform))
            .collect();
        Ok((
            provider.spec.server.clone(),
            manifest.calls(&provider.spec, check),
        ))
    }

    // ── Provider registrations ────────────────────────────────────────

    /// The platform's registrations and the workspace's own.
    pub async fn list_providers(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<ProviderRegistration>, ProviderStateError> {
        Ok(self.registrations.list(tenant).await?)
    }

    pub async fn get_provider(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        self.registrations
            .get(tenant, name)
            .await?
            .ok_or_else(|| ProviderStateError::NotFound(format!("no provider named {name}")))
    }

    /// The platform's registrations alone, for a person who may not see the
    /// workspace's own.
    pub async fn list_platform_providers(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<ProviderRegistration>, ProviderStateError> {
        let mut list = self.registrations.list(tenant).await?;
        list.retain(|r| r.tenant_id.is_none());
        Ok(list)
    }

    /// The platform's registration `name`, for a person who may not see the
    /// workspace's own. Any other name is refused in the same words, whether
    /// or not the workspace has it.
    pub async fn get_platform_provider(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        self.registrations
            .get(tenant, name)
            .await?
            .filter(|r| r.tenant_id.is_none())
            .ok_or_else(|| ProviderStateError::Forbidden(TEAM_PROVIDERS_REFUSED.to_string()))
    }

    /// Every problem with a manifest, for a person who may not see the
    /// workspace's own registrations: one naming a provider that is not the
    /// platform's is answered with that alone.
    pub async fn validate_on_platform(&self, tenant: &TenantId, yaml: &str) -> Vec<String> {
        let manifest = match ProviderStateManifest::from_yaml(yaml) {
            Ok(manifest) => manifest,
            Err(e) => return vec![e],
        };
        match self
            .get_platform_provider(tenant, &manifest.spec.provider)
            .await
        {
            Ok(_) => self.validate(tenant, yaml).await,
            Err(e) => vec![e.to_string()],
        }
    }

    /// Store the workspace's registration of `spec.name`, replacing one of
    /// that name. A platform registration's name is not taken.
    pub async fn save_provider(
        &self,
        tenant: &TenantId,
        spec: ProviderRegistrationSpec,
        actor: &str,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        let problems = spec.problems();
        if !problems.is_empty() {
            return Err(ProviderStateError::Invalid(problems));
        }
        if let Some(existing) = self.registrations.get(tenant, &spec.name).await? {
            if existing.tenant_id.is_none() {
                return Err(ProviderStateError::Conflict(format!(
                    "{} is a platform provider; choose another name",
                    spec.name
                )));
            }
        }
        Ok(self.registrations.upsert(tenant, &spec, actor).await?)
    }

    /// Remove the workspace's own registration, unless an active state of
    /// the workspace names it.
    pub async fn remove_provider(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<(), ProviderStateError> {
        let existing = self.get_provider(tenant, name).await?;
        if existing.tenant_id.is_none() {
            return Err(ProviderStateError::Forbidden(format!(
                "{name} is a platform provider; a workspace does not remove it"
            )));
        }
        let using: Vec<String> = self
            .repo
            .list_active(tenant)
            .await?
            .into_iter()
            .filter(|s| s.manifest.spec.provider == name)
            .map(|s| s.name)
            .collect();
        if !using.is_empty() {
            return Err(ProviderStateError::Conflict(format!(
                "{name} is the provider of {}; archive them first",
                using.join(", ")
            )));
        }
        if self.registrations.remove(tenant, name).await? {
            Ok(())
        } else {
            Err(ProviderStateError::NotFound(format!(
                "no provider named {name}"
            )))
        }
    }
}

#[cfg(test)]
#[path = "provider_state_service_tests.rs"]
mod tests;
