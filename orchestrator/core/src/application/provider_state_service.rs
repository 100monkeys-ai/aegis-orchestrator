// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider states (ADR-157 D11): register, version, read and archive a
//! tenant's declared provider objects. Planning and applying are workflow
//! steps (`provider_state_plan`, `provider_state_apply`), because each is a
//! provider tool call made as the run's person with the binding the run
//! chose; this service owns the resource.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use crate::application::provider_apply_holds::{
    one_at_a_time, ApplyName, InMemoryProviderApplyHolds, ProviderApplyHolds, Timing,
};
use crate::domain::platform_values::{self, PlatformValues};
use crate::domain::provider_api::{ApiCatalogue, ApiDescription, ApiOwner};
use crate::domain::provider_read_confirmation::{
    ReadConfirmation, ReadConfirmationRepository, ReadGrant,
};
use crate::domain::provider_registration::{
    calls_sha256, ProviderCall, ProviderRegistration, ProviderRegistrationRepository,
    ProviderRegistrationSpec, RegistrationPin,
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
    /// The platform's values a state names as `((platform.NAME))` (AEGIS
    /// ADR-171), each given as its reach says: a state that names one this
    /// orchestrator does not have for its workspace is refused.
    platform: PlatformValues,
    /// Whose yes stands for the read tools of a registration that names an
    /// own MCP server. Without it nobody's does.
    confirmations: Option<Arc<dyn ReadConfirmationRepository>>,
    /// Where a stored API is looked up before a registration that names it is
    /// kept. Without it no such registration is.
    apis: OnceLock<Weak<dyn ApiCatalogue>>,
    /// Who applies to which provider now; this process's own unless the
    /// members share a store.
    holds: Arc<dyn ProviderApplyHolds>,
}

/// Who ends the confirmations of a registration that is removed.
const REGISTRATION_REMOVED: &str = "aegis-system:provider-registration-removed";

impl ProviderStateService {
    pub fn new(
        repo: Arc<dyn ProviderStateRepository>,
        registrations: Arc<dyn ProviderRegistrationRepository>,
    ) -> Self {
        Self {
            repo,
            registrations,
            platform: PlatformValues::default(),
            confirmations: None,
            apis: OnceLock::new(),
            holds: Arc::new(InMemoryProviderApplyHolds::default()),
        }
    }

    /// Share the holds of running applies with the other members.
    pub fn with_apply_holds(mut self, holds: Arc<dyn ProviderApplyHolds>) -> Self {
        self.holds = holds;
        self
    }

    /// `work`, the apply `name`, run while no other apply changes `server`
    /// for `tenant` (ADR-157 E3).
    pub async fn in_turn(
        &self,
        tenant: &TenantId,
        server: &str,
        name: &ApplyName,
        work: impl std::future::Future<Output = serde_json::Value>,
    ) -> serde_json::Value {
        let holds = self.holds.as_ref();
        one_at_a_time(holds, tenant, server, name, Timing::default(), work).await
    }

    /// Where stored APIs are looked up, given once: whoever answers for them
    /// is built after this service and holds it. `false`: it was given before.
    pub fn set_api_catalogue(&self, apis: Weak<dyn ApiCatalogue>) -> bool {
        self.apis.set(apis).is_ok()
    }

    /// Where the confirmed read tools of own servers' registrations stand.
    pub fn with_read_confirmations(mut self, store: Arc<dyn ReadConfirmationRepository>) -> Self {
        self.confirmations = Some(store);
        self
    }

    /// The platform's values, for `((platform.NAME))`.
    pub fn with_platform_values(mut self, platform: PlatformValues) -> Self {
        self.platform = platform;
        self
    }

    /// `text` as a report of `tenant`'s run may hold it: a value of that
    /// workspace stands as its placeholder.
    pub fn hide(&self, tenant: &TenantId, text: String) -> String {
        self.platform.hide(tenant, text)
    }

    /// Every problem of `manifest` with its registration `provider`. A value
    /// of one workspace goes only to a provider the platform registered.
    fn problems(
        manifest: &ProviderStateManifest,
        provider: Option<&ProviderRegistration>,
    ) -> Vec<String> {
        let mut problems = manifest.problems(provider.map(|r| &r.spec));
        if provider.is_some_and(|r| r.tenant_id.is_some()) {
            problems.extend(
                platform_values::of_one_workspace(&manifest.spec.resources)
                    .into_iter()
                    .map(|name| {
                        format!("((platform.{name})) is given only to a provider of the platform")
                    }),
            );
        }
        problems
    }

    /// Parse `yaml` and validate it against the registration its
    /// `spec.provider` names in `tenant`'s workspace now, which is answered
    /// with it.
    async fn parse(
        &self,
        tenant: &TenantId,
        yaml: &str,
    ) -> Result<(ProviderStateManifest, ProviderRegistration), ProviderStateError> {
        let manifest = ProviderStateManifest::from_yaml(yaml)
            .map_err(|e| ProviderStateError::Invalid(vec![e]))?;
        let provider = self
            .registrations
            .get(tenant, &manifest.spec.provider)
            .await?;
        let problems = Self::problems(&manifest, provider.as_ref());
        match provider {
            Some(provider) if problems.is_empty() => Ok((manifest, provider)),
            _ => Err(ProviderStateError::Invalid(problems)),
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

    /// Store a manifest as the next active version of its name. It keeps the
    /// registration it was checked against, as that stands now.
    pub async fn register(
        &self,
        tenant: &TenantId,
        yaml: &str,
        actor: &str,
    ) -> Result<ProviderState, ProviderStateError> {
        let (manifest, provider) = self.parse(tenant, yaml).await?;
        Ok(self
            .repo
            .save_version(tenant, yaml, &manifest, &provider.pin(), actor)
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

    /// Every stored version of `name`, the newest first, an archived state's
    /// too; a name that was never registered is not found.
    pub async fn versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Vec<crate::domain::state_versions::StateVersion>, ProviderStateError> {
        let versions = self.repo.list_versions(tenant, name).await?;
        if versions.is_empty() {
            return Err(ProviderStateError::NotFound(format!(
                "no provider state named {name}"
            )));
        }
        Ok(versions)
    }

    /// One stored version of `name`, active or not.
    pub async fn version(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> Result<ProviderState, ProviderStateError> {
        self.repo
            .get_version(tenant, name, version)
            .await?
            .ok_or_else(|| {
                ProviderStateError::NotFound(format!(
                    "no provider state named {name}, version {version}"
                ))
            })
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
    /// each kind resolved through the registration it was stored with, with
    /// every `((platform.NAME))` replaced by its value. A state that does
    /// not validate against it is refused, and so is one naming a
    /// platform value this orchestrator does not have. A plan calls what a
    /// platform registration names; through one of the workspace's own it
    /// calls only what `plan_may_call` allows `person`, for whom the
    /// plan or apply acts.
    pub async fn calls(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
        person: Option<&str>,
        check: bool,
    ) -> Result<(String, Vec<(String, ProviderCall)>), ProviderStateError> {
        self.calls_through(tenant, state, person, check, false)
            .await
    }

    /// [`Self::calls`] of a state whose registration names an own MCP server
    /// (AEGIS DEC-137 c10): whoever makes them asks before each read whether
    /// its person's yes stands.
    pub async fn calls_on_own_server(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
        person: Option<&str>,
        check: bool,
    ) -> Result<(String, Vec<(String, ProviderCall)>), ProviderStateError> {
        self.calls_through(tenant, state, person, check, true).await
    }

    /// The registration `state` was stored with. A later version of it changes
    /// nothing the state does (ADR-157 M11).
    pub async fn registration_of(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        let pin = state.registration.as_ref().ok_or_else(|| {
            ProviderStateError::NotFound(format!(
                "the provider state {} names no provider that is registered here; register the provider and store the state again",
                state.name
            ))
        })?;
        self.registration_at(tenant, pin).await
    }

    /// The version of a registration that `pin` names, where it is what it was.
    pub async fn registration_at(
        &self,
        tenant: &TenantId,
        pin: &RegistrationPin,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        let found = self.provider_version(tenant, pin.id, pin.version).await?;
        if found.sha256 == pin.sha256 {
            Ok(found)
        } else {
            Err(ProviderStateError::Conflict(format!(
                "version {} of the provider {} is not what it was when the state was stored; store the state again",
                found.version, found.spec.name
            )))
        }
    }

    /// The version `version` of the registration `id`.
    pub async fn provider_version(
        &self,
        tenant: &TenantId,
        id: uuid::Uuid,
        version: i32,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        self.registrations
            .get_version(tenant, id, version)
            .await?
            .ok_or_else(|| {
                ProviderStateError::NotFound(
                    "the version of the provider that this goes through is not registered here; register the provider and store the state again".into(),
                )
            })
    }

    /// The registration an apply of `state` goes through, and the calls it
    /// makes through it: both of one read.
    pub async fn apply_calls(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
    ) -> Result<(ProviderRegistration, Vec<(String, ProviderCall)>), ProviderStateError> {
        self.made_out(tenant, state, false).await
    }

    /// `state`'s registration and every call of a plan (`check`) or an apply
    /// through it, whether or not a plan may make it.
    async fn made_out(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
        check: bool,
    ) -> Result<(ProviderRegistration, Vec<(String, ProviderCall)>), ProviderStateError> {
        let provider = self.registration_of(tenant, state).await?;
        let problems = Self::problems(&state.manifest, Some(&provider));
        if !problems.is_empty() {
            return Err(ProviderStateError::Invalid(problems));
        }
        // Also of a row that was written by hand.
        let owner = provider.api_owner();
        let mut refused = provider.spec.owner_problems(owner);
        refused.extend(provider.spec.rights_problems());
        refused.extend(provider.spec.repository_problems());
        let of_apis = provider
            .spec
            .kinds
            .iter()
            .filter(|kind| kind.api().is_some());
        refused.extend(of_apis.flat_map(|kind| kind.list_problems()));
        if !refused.is_empty() {
            return Err(ProviderStateError::Invalid(refused));
        }
        let resources = &state.manifest.spec.resources;
        let platform = self.platform.for_workspace(tenant);
        if let Some(reason) = platform.unavailable(&platform_values::used(resources)) {
            return Err(ProviderStateError::Unavailable(reason));
        }
        let mut manifest = state.manifest.clone();
        manifest.spec.resources = resources
            .iter()
            .map(|r| platform_values::render(r, &platform))
            .collect();
        let mut calls = manifest.calls(&provider.spec, check);
        for (_, call) in &mut calls {
            if let ProviderCall::Converge(converge) = call {
                if let Some(api) = &mut converge.api {
                    api.owner = owner;
                    api.pin = Some(provider.pin());
                }
            }
        }
        Ok((provider, calls))
    }

    async fn calls_through(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
        person: Option<&str>,
        check: bool,
        own_server: bool,
    ) -> Result<(String, Vec<(String, ProviderCall)>), ProviderStateError> {
        let (provider, mut calls) = self.made_out(tenant, state, check).await?;
        if check {
            let tools = self
                .plan_may_call(&provider, tenant, person, state, &calls, own_server)
                .await?;
            // The yes to an own server's read tools says nothing of an API.
            let operations = if own_server && calls.iter().any(|(_, call)| call.on_api()) {
                self.plan_may_call(&provider, tenant, person, state, &calls, false)
                    .await?
            } else {
                tools
            };
            for (_, call) in &mut calls {
                let may = if call.on_api() { operations } else { tools };
                if !may {
                    *call = call.not_checked();
                }
            }
        }
        Ok((provider.spec.server, calls))
    }

    /// The digest of what an apply of `state` calls now, where any of it is
    /// an operation of a stored API: a yes to the apply is to these calls.
    pub async fn api_calls_sha256(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
    ) -> Option<String> {
        // One that cannot be made out is refused when it is applied.
        let (server, calls) = self.calls(tenant, state, None, false).await.ok()?;
        calls
            .iter()
            .any(|(_, call)| call.on_api())
            .then(|| calls_sha256(&server, &calls))
    }

    /// Whether a plan acting for `person` may make `calls`: the one place
    /// that says so. A platform registration names tools that read. Through
    /// one of the workspace's own, an apply of this version with the same
    /// calls was approved for the same person, whose credential they carry;
    /// a run with no person has approved none. On an own MCP server the
    /// person's yes to its read tools takes the place of that apply (AEGIS
    /// DEC-137 c10): it is compared with what is stored when each read is
    /// made, so nothing here stands for it. A code tool runs code and is no
    /// read, so no plan calls one there.
    async fn plan_may_call(
        &self,
        provider: &ProviderRegistration,
        tenant: &TenantId,
        person: Option<&str>,
        state: &ProviderState,
        calls: &[(String, ProviderCall)],
        own_server: bool,
    ) -> Result<bool, ProviderStateError> {
        if provider.tenant_id.is_none() {
            return Ok(true);
        }
        if own_server {
            return Ok(!calls
                .iter()
                .any(|(_, call)| matches!(call, ProviderCall::Execute { .. })));
        }
        let Some(person) = person else {
            return Ok(false);
        };
        let digest = calls_sha256(&provider.spec.server, calls);
        Ok(self
            .repo
            .was_applied(tenant, person, &state.name, state.version, &digest)
            .await?)
    }

    /// Record that `person` had an apply of `version` of `name` approved,
    /// which is about to make `calls` on `server`.
    pub async fn record_apply(
        &self,
        tenant: &TenantId,
        person: &str,
        name: &str,
        version: i32,
        server: &str,
        calls: &[(String, ProviderCall)],
    ) -> Result<(), ProviderStateError> {
        let digest = calls_sha256(server, calls);
        Ok(self
            .repo
            .record_apply(tenant, person, name, version, &digest)
            .await?)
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

    /// Every API `spec` names must be one this workspace stored, and list the
    /// operations `spec` maps to it.
    async fn check_apis(
        &self,
        tenant: &TenantId,
        spec: &ProviderRegistrationSpec,
    ) -> Result<(), ProviderStateError> {
        let mut described: HashMap<uuid::Uuid, ApiDescription> = HashMap::new();
        let mut problems = Vec::new();
        for (i, kind) in spec.kinds.iter().enumerate() {
            let Some(api) = kind.api() else { continue };
            let description = match described.entry(api) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(unknown) => {
                    let apis = self.apis.get().and_then(|apis| apis.upgrade());
                    let apis = apis.ok_or_else(|| {
                        ProviderStateError::Unavailable(
                            "this node reaches no gateway, so an api cannot be checked".into(),
                        )
                    })?;
                    match apis.describe(tenant, api, ApiOwner::Workspace).await {
                        Ok(description) => unknown.insert(description),
                        Err(why) => {
                            problems.push(format!("kinds[{i}]: {why}"));
                            continue;
                        }
                    }
                }
            };
            problems.extend(
                kind.operation_problems(description)
                    .into_iter()
                    .map(|problem| format!("kinds[{i}]: {problem}")),
            );
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ProviderStateError::Invalid(problems))
        }
    }

    /// Store the workspace's registration of `spec.name`, as the next version
    /// of one of that name. A platform registration's name is not taken.
    pub async fn save_provider(
        &self,
        tenant: &TenantId,
        spec: ProviderRegistrationSpec,
        actor: &str,
    ) -> Result<ProviderRegistration, ProviderStateError> {
        let mut problems = spec.problems();
        problems.extend(spec.owner_problems(ApiOwner::Workspace));
        if !problems.is_empty() {
            return Err(ProviderStateError::Invalid(problems));
        }
        self.check_apis(tenant, &spec).await?;
        if let Some(existing) = self.registrations.get(tenant, &spec.name).await? {
            if existing.tenant_id.is_none() {
                return Err(ProviderStateError::Conflict(format!(
                    "{} is a platform provider; choose another name",
                    spec.name
                )));
            }
            // Before the change is stored, so none outlives what it covers.
            let same = existing.spec.server == spec.server && existing.spec.kinds == spec.kinds;
            if let Some(store) = self.confirmations.as_ref().filter(|_| !same) {
                store.end_for_registration(existing.id, actor).await?;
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
        if let Some(store) = &self.confirmations {
            store
                .end_for_registration(existing.id, REGISTRATION_REMOVED)
                .await?;
        }
        if self.registrations.remove(tenant, name).await? {
            Ok(())
        } else {
            Err(ProviderStateError::NotFound(format!(
                "no provider named {name}"
            )))
        }
    }

    // ── The confirmed reads of an own server's registration ───────────

    /// Store `user_sub`'s yes to what `grant` covers, given on the card
    /// `approval_id`.
    pub async fn confirm_reads(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        grant: &ReadGrant,
        approval_id: uuid::Uuid,
    ) -> Result<ReadConfirmation, ProviderStateError> {
        let store = self.confirmations.as_ref().ok_or_else(|| {
            ProviderStateError::Unavailable("this node stores no confirmation of reads".into())
        })?;
        let confirmation = ReadConfirmation::new(tenant, user_sub, grant, approval_id);
        store.confirm(&confirmation).await?;
        Ok(confirmation)
    }

    /// Record that `tool` is about to be called under `confirmation`.
    pub async fn record_read(
        &self,
        confirmation: &ReadConfirmation,
        tool: &str,
    ) -> Result<(), ProviderStateError> {
        let store = self.confirmations.as_ref().ok_or_else(|| {
            ProviderStateError::Unavailable("this node stores no confirmation of reads".into())
        })?;
        Ok(store.record_call(confirmation, tool).await?)
    }

    /// `user_sub`'s standing yes, where it covers exactly `grant`.
    pub async fn reads_confirmed(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        grant: &ReadGrant,
    ) -> Result<Option<ReadConfirmation>, ProviderStateError> {
        let Some(store) = &self.confirmations else {
            return Ok(None);
        };
        let found = store.find(tenant, user_sub, grant.registration_id).await?;
        Ok(found.filter(|c| c.covers_sha256 == grant.sha256()))
    }

    /// The reads `user_sub` confirmed in this workspace.
    pub async fn list_read_confirmations(
        &self,
        tenant: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ReadConfirmation>, ProviderStateError> {
        match &self.confirmations {
            Some(store) => Ok(store.list_for_user(tenant, user_sub).await?),
            None => Ok(Vec::new()),
        }
    }

    /// `user_sub` takes their yes `id` back.
    pub async fn withdraw_reads(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        id: uuid::Uuid,
    ) -> Result<(), ProviderStateError> {
        let withdrawn = match &self.confirmations {
            Some(store) => store.withdraw(tenant, user_sub, id).await?,
            None => false,
        };
        if withdrawn {
            Ok(())
        } else {
            Err(ProviderStateError::NotFound(
                "no such confirmation of yours".into(),
            ))
        }
    }
}

#[cfg(test)]
#[path = "provider_state_service_tests.rs"]
mod tests;
