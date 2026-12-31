// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workload identity registry's service (AEGIS ADR-164 W1, W1a, W2):
//! who may change a tenant's issuers and bindings, what a change must meet,
//! and the change itself, written with its audit row.
//!
//! A change is checked twice: when its call arrives, before its approval
//! request is stored, so a refused change never reaches a person; and again
//! when its person approves it, against the registry and the caller's role
//! as they then stand. The write itself is the repository's one transaction
//! of the record and its `admin_audit_log` row.
//!
//! The caller is a person in the tenant: in a person's own workspace, that
//! person; in a team's, one of its managers (an owner or an admin). No
//! other tenant holds a registry.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::application::person_tier::PersonTiers;
use crate::domain::deploy_environment::{
    validate_environment, EnvironmentRecord, EnvironmentRepository, EnvironmentSpec,
};
use crate::domain::profile::{ProfileId, ProfileRepository};
use crate::domain::publish_binding::{
    refuse_a_shared_image, validate_publish_binding, PublishBindingRecord,
    PublishBindingRepository, PublishBindingSpec,
};
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::{MembershipRepository, MembershipStatus, TeamRepository};
use crate::domain::workload_identity::{
    context_within_tier, validate_binding, validate_issuer, Binding, BindingSpec, Issuer,
    IssuerSpec, WorkloadIdentityRepository,
};

/// The argument a change's stored call carries the record as it stood when
/// the call arrived, for its approval card. Never a caller's argument.
pub const CURRENT_ARGUMENT: &str = "current";

/// The sentence a non-manager of a team is refused with.
pub const MANAGERS_ONLY: &str =
    "Only a manager of this team (an owner or an admin) may change its workload identities.";

const NOT_CONFIGURED: &str =
    "Workload identity is not configured on this node: it has no API origin to name a workspace by.";

const NO_PUBLISH_BINDINGS: &str =
    "Publish bindings are not available on this node: it has no database to keep them in.";

const NO_ENVIRONMENTS: &str = "Deploy environments are not available on this node.";

/// How many of the runs that last entered an environment its listing shows.
const LISTED_DEPLOYMENTS: i64 = 10;

/// Whether a person manages the team whose tenant is given.
#[async_trait]
pub trait TeamManagers: Send + Sync {
    async fn manages(&self, tenant: &TenantId, user_sub: &str) -> anyhow::Result<bool>;
}

/// [`TeamManagers`] over the team and membership stores: an active owner or
/// admin membership of the team anchored at the tenant, the role that
/// manages a team's members and its credential grants.
pub struct MembershipTeamManagers {
    pub teams: Arc<dyn TeamRepository>,
    pub memberships: Arc<dyn MembershipRepository>,
}

#[async_trait]
impl TeamManagers for MembershipTeamManagers {
    async fn manages(&self, tenant: &TenantId, user_sub: &str) -> anyhow::Result<bool> {
        let Some(team) = self.teams.find_by_tenant_id(tenant).await? else {
            return Ok(false);
        };
        Ok(self
            .memberships
            .find_by_team(&team.id)
            .await?
            .into_iter()
            .any(|m| {
                m.user_id == user_sub
                    && m.status == MembershipStatus::Active
                    && m.role.can_manage_membership()
            }))
    }
}

/// Whether `user_sub` may change `tenant`'s workload identities: the person
/// of their own workspace, or a manager of a team's. The same people answer
/// a workload's calls (AEGIS ADR-164 W9).
async fn authorize_person(
    managers: &dyn TeamManagers,
    tenant: &TenantId,
    user_sub: &str,
) -> Result<(), String> {
    if user_sub.is_empty() {
        return Err("A workload identity is changed by a person, on their approval.".into());
    }
    if tenant.is_team() {
        return match managers.manages(tenant, user_sub).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(MANAGERS_ONLY.to_string()),
            Err(e) => Err(store_failed(e)),
        };
    }
    if tenant.as_str().starts_with("u-")
        && TenantId::for_consumer_user(user_sub).ok().as_ref() == Some(tenant)
    {
        return Ok(());
    }
    Err("Workload identities belong to a person's or a team's workspace, changed by its person or its managers.".to_string())
}

/// Who answers a workload's call (AEGIS ADR-164 W9): exactly those
/// [`WorkloadIdentityService::authorize`] admits, a personal workspace's
/// person or a team's managers.
pub struct RegistryApprovers {
    pub managers: Arc<dyn TeamManagers>,
}

#[async_trait]
impl crate::application::tool_approval_service::WorkloadApprovers for RegistryApprovers {
    async fn may_answer(&self, tenant: &TenantId, user_sub: &str) -> bool {
        authorize_person(self.managers.as_ref(), tenant, user_sub)
            .await
            .is_ok()
    }
}

/// Which change a call makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryChangeKind {
    IssuerPut,
    IssuerDelete,
    BindingPut,
    BindingDelete,
    /// AEGIS ADR-174 D6, Update of 2026-12-22: a Carbon tree's publish
    /// binding, put or deleted by the same people, through the same gate.
    PublishBindingPut,
    PublishBindingDelete,
    /// Carbon Forge ADR-0217 D3.9: a deploy environment, put or deleted by
    /// the same people, through the same gate.
    EnvironmentPut,
    EnvironmentDelete,
}

/// The tenant's issuers and bindings, and every change to them.
pub struct WorkloadIdentityService {
    repo: Arc<dyn WorkloadIdentityRepository>,
    profiles: Arc<dyn ProfileRepository>,
    managers: Arc<dyn TeamManagers>,
    /// The deployment's public API origin, e.g. `https://api.myzaru.com`;
    /// `None` refuses every issuer put.
    api_origin: Option<String>,
    /// Each person's tier, read when a binding is put: its context is
    /// capped at the tier of the person putting it (ADR-164 W1, Update of
    /// 2026-12-17). The daemon always sets it; `None` caps nothing.
    tiers: Option<Arc<dyn PersonTiers>>,
    /// The tenant's publish bindings (AEGIS ADR-174 D6, Update of
    /// 2026-12-22); `None` refuses every publish binding change.
    publish: Option<Arc<dyn PublishBindingRepository>>,
    /// The tenant's deploy environments (Carbon Forge ADR-0217 D3.9); `None`
    /// refuses every environment change.
    environments: Option<Arc<dyn EnvironmentRepository>>,
}

fn arg_str<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("`{name}` is required"))
}

/// `args` without the keys named, as an object.
fn without(args: &Value, keys: &[&str]) -> Value {
    let mut map: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    for key in keys {
        map.remove(*key);
    }
    Value::Object(map)
}

fn store_failed(e: impl std::fmt::Display) -> String {
    tracing::error!(error = %e, "the workload identity store failed");
    "The workload identity store failed; nothing was changed.".to_string()
}

impl WorkloadIdentityService {
    pub fn new(
        repo: Arc<dyn WorkloadIdentityRepository>,
        profiles: Arc<dyn ProfileRepository>,
        managers: Arc<dyn TeamManagers>,
        api_origin: Option<String>,
    ) -> Self {
        Self {
            repo,
            profiles,
            managers,
            api_origin: api_origin.map(|o| o.trim_end_matches('/').to_string()),
            tiers: None,
            publish: None,
            environments: None,
        }
    }

    /// Keep the tenant's publish bindings in `repo` (AEGIS ADR-174 D6,
    /// Update of 2026-12-22), changed through the same gate as the
    /// registry's bindings.
    pub fn with_publish_bindings(mut self, repo: Arc<dyn PublishBindingRepository>) -> Self {
        self.publish = Some(repo);
        self
    }

    fn publish_repo(&self) -> Result<&Arc<dyn PublishBindingRepository>, String> {
        self.publish
            .as_ref()
            .ok_or_else(|| NO_PUBLISH_BINDINGS.to_string())
    }

    /// A publish binding as a put gives it, every rule checked: no image of
    /// it is another tree's.
    async fn parse_publish_binding(
        &self,
        tenant: &TenantId,
        args: &Value,
    ) -> Result<PublishBindingSpec, String> {
        let spec: PublishBindingSpec =
            serde_json::from_value(without(args, &[CURRENT_ARGUMENT]))
                .map_err(|e| format!("The publish binding is malformed: {e}"))?;
        validate_publish_binding(&spec)?;
        let bindings = self
            .publish_repo()?
            .list(tenant)
            .await
            .map_err(store_failed)?;
        refuse_a_shared_image(&spec, &bindings)?;
        Ok(spec)
    }

    async fn publish_binding_of(
        &self,
        tenant: &TenantId,
        args: &Value,
    ) -> Result<PublishBindingRecord, String> {
        let name = arg_str(args, "name")?;
        self.publish_repo()?
            .find(tenant, name)
            .await
            .map_err(store_failed)?
            .ok_or_else(|| format!("This workspace has no publish binding {name:?}."))
    }

    /// Keep the tenant's deploy environments in `repo` (Carbon Forge
    /// ADR-0217 D3.9), changed through the same gate as the registry's
    /// bindings.
    pub fn with_environments(mut self, repo: Arc<dyn EnvironmentRepository>) -> Self {
        self.environments = Some(repo);
        self
    }

    fn environment_repo(&self) -> Result<&Arc<dyn EnvironmentRepository>, String> {
        self.environments
            .as_ref()
            .ok_or_else(|| NO_ENVIRONMENTS.to_string())
    }

    /// An environment as a put gives it, every rule checked: a reviewer is a
    /// person who may answer this tenant's workloads.
    async fn parse_environment(
        &self,
        tenant: &TenantId,
        args: &Value,
    ) -> Result<EnvironmentSpec, String> {
        let spec: EnvironmentSpec = serde_json::from_value(without(args, &[CURRENT_ARGUMENT]))
            .map_err(|e| format!("The environment is malformed: {e}"))?;
        validate_environment(&spec)?;
        for reviewer in &spec.reviewers {
            self.authorize(tenant, reviewer).await.map_err(|why| {
                format!("`reviewers` {reviewer:?} may not review this workspace's deploys: {why}")
            })?;
        }
        Ok(spec)
    }

    async fn environment_of(
        &self,
        tenant: &TenantId,
        args: &Value,
    ) -> Result<EnvironmentRecord, String> {
        let name = arg_str(args, "name")?;
        self.environment_repo()?
            .find(tenant, name)
            .await
            .map_err(store_failed)?
            .ok_or_else(|| format!("This workspace has no environment {name:?}."))
    }

    /// Read each person's tier from `tiers`, to cap the context of a binding
    /// they put at their own tier (ADR-164 W1 and Trigger clause 11).
    pub fn with_person_tiers(mut self, tiers: Arc<dyn PersonTiers>) -> Self {
        self.tiers = Some(tiers);
        self
    }

    /// Refuse a binding whose context carries a Zaru tier above the tier of
    /// `user_sub`, the person putting it, read now. A tier that cannot be
    /// read refuses the change rather than guess.
    async fn within_owners_tier(&self, spec: &BindingSpec, user_sub: &str) -> Result<(), String> {
        let Some(tiers) = self.tiers.as_ref() else {
            return Ok(());
        };
        let tier = tiers.tier_of(user_sub).await.map_err(|e| {
            tracing::warn!(error = %e, "a binding's owner's tier could not be read");
            "Your tier could not be read; nothing was changed.".to_string()
        })?;
        context_within_tier(&spec.security_context, &tier)
    }

    /// Whether `user_sub` may change `tenant`'s registry: the person of
    /// their own workspace, or a manager of a team's.
    pub async fn authorize(&self, tenant: &TenantId, user_sub: &str) -> Result<(), String> {
        authorize_person(self.managers.as_ref(), tenant, user_sub).await
    }

    fn parse_issuer(&self, tenant: &TenantId, args: &Value) -> Result<IssuerSpec, String> {
        let spec: IssuerSpec = serde_json::from_value(without(args, &[CURRENT_ARGUMENT]))
            .map_err(|e| format!("The issuer is malformed: {e}"))?;
        let origin = self.api_origin.as_deref().ok_or(NOT_CONFIGURED)?;
        validate_issuer(&spec, tenant, origin)?;
        Ok(spec)
    }

    async fn issuer_of(&self, tenant: &TenantId, args: &Value) -> Result<Issuer, String> {
        let iss = arg_str(args, "issuer")?;
        let workspace = tenant.as_str();
        self.repo
            .find_issuer(tenant, iss)
            .await
            .map_err(store_failed)?
            .ok_or_else(|| format!("This workspace ({workspace}) trusts no issuer {iss:?}."))
    }

    async fn parse_binding(
        &self,
        tenant: &TenantId,
        args: &Value,
    ) -> Result<(Issuer, BindingSpec), String> {
        let issuer = self.issuer_of(tenant, args).await?;
        let spec: BindingSpec =
            serde_json::from_value(without(args, &["issuer", CURRENT_ARGUMENT]))
                .map_err(|e| format!("The binding is malformed: {e}"))?;
        validate_binding(&spec, issuer.spec.kind)?;
        let profile = self
            .profiles
            .find(&ProfileId(spec.profile))
            .await
            .map_err(store_failed)?;
        if !profile.is_some_and(|p| &p.tenant_id == tenant) {
            return Err(format!(
                "`profile` {} is no active profile of this workspace ({}), the one this call acts in.",
                spec.profile,
                tenant.as_str()
            ));
        }
        Ok((issuer, spec))
    }

    /// Check a change as its call arrives, as `user_sub` in `tenant`, and
    /// answer the record it changes as it stands now (null for none).
    pub async fn admit(
        &self,
        kind: RegistryChangeKind,
        tenant: &TenantId,
        user_sub: &str,
        args: &Value,
    ) -> Result<Value, String> {
        if args.get(CURRENT_ARGUMENT).is_some() {
            return Err(format!(
                "`{CURRENT_ARGUMENT}` is not an argument a caller gives"
            ));
        }
        self.authorize(tenant, user_sub).await?;
        let current = match kind {
            RegistryChangeKind::IssuerPut => {
                let spec = self.parse_issuer(tenant, args)?;
                self.repo
                    .find_issuer(tenant, &spec.issuer)
                    .await
                    .map_err(store_failed)?
                    .map(|i| json!(i))
            }
            RegistryChangeKind::IssuerDelete => {
                let issuer = self.issuer_of(tenant, args).await?;
                self.refuse_while_bound(tenant, &issuer).await?;
                Some(json!(issuer))
            }
            RegistryChangeKind::BindingPut => {
                let (issuer, spec) = self.parse_binding(tenant, args).await?;
                self.within_owners_tier(&spec, user_sub).await?;
                self.repo
                    .find_binding(tenant, issuer.id, &spec.name)
                    .await
                    .map_err(store_failed)?
                    .map(|b| json!(b))
            }
            RegistryChangeKind::BindingDelete => {
                let issuer = self.issuer_of(tenant, args).await?;
                let name = arg_str(args, "name")?;
                let binding = self
                    .repo
                    .find_binding(tenant, issuer.id, name)
                    .await
                    .map_err(store_failed)?
                    .ok_or_else(|| format!("The issuer has no binding {name:?}."))?;
                Some(json!(binding))
            }
            RegistryChangeKind::PublishBindingPut => {
                let spec = self.parse_publish_binding(tenant, args).await?;
                self.publish_repo()?
                    .find(tenant, &spec.name)
                    .await
                    .map_err(store_failed)?
                    .map(|b| json!(b))
            }
            RegistryChangeKind::PublishBindingDelete => {
                Some(json!(self.publish_binding_of(tenant, args).await?))
            }
            RegistryChangeKind::EnvironmentPut => {
                let spec = self.parse_environment(tenant, args).await?;
                self.environment_repo()?
                    .find(tenant, &spec.name)
                    .await
                    .map_err(store_failed)?
                    .map(|e| json!(e))
            }
            RegistryChangeKind::EnvironmentDelete => {
                Some(json!(self.environment_of(tenant, args).await?))
            }
        };
        Ok(current.unwrap_or(Value::Null))
    }

    async fn refuse_while_bound(&self, tenant: &TenantId, issuer: &Issuer) -> Result<(), String> {
        let bound = self
            .repo
            .list_bindings(tenant)
            .await
            .map_err(store_failed)?
            .into_iter()
            .filter(|b| b.issuer_id == issuer.id)
            .count();
        if bound > 0 {
            return Err(format!(
                "The issuer {:?} still has {bound} binding(s); delete them first.",
                issuer.spec.issuer
            ));
        }
        Ok(())
    }

    /// Make a change on its person's approval, every rule checked again,
    /// and write it with its audit row. Answers the record before and after.
    pub async fn apply(
        &self,
        kind: RegistryChangeKind,
        tenant: &TenantId,
        user_sub: &str,
        args: &Value,
    ) -> Result<Value, String> {
        self.authorize(tenant, user_sub).await?;
        let answer = match kind {
            RegistryChangeKind::IssuerPut => {
                let spec = self.parse_issuer(tenant, args)?;
                let change = self
                    .repo
                    .put_issuer(tenant, &spec, user_sub)
                    .await
                    .map_err(store_failed)?;
                json!({ "before": change.before, "after": change.after })
            }
            RegistryChangeKind::IssuerDelete => {
                let issuer = self.issuer_of(tenant, args).await?;
                self.refuse_while_bound(tenant, &issuer).await?;
                let change = self
                    .repo
                    .delete_issuer(tenant, &issuer.spec.issuer, user_sub)
                    .await
                    .map_err(store_failed)?
                    .ok_or("The issuer was already deleted.")?;
                json!({ "deleted": true, "before": change.before })
            }
            RegistryChangeKind::BindingPut => {
                let (issuer, spec) = self.parse_binding(tenant, args).await?;
                self.within_owners_tier(&spec, user_sub).await?;
                let change = self
                    .repo
                    .put_binding(tenant, issuer.id, &spec, user_sub)
                    .await
                    .map_err(store_failed)?;
                json!({ "before": change.before, "after": change.after })
            }
            RegistryChangeKind::BindingDelete => {
                let issuer = self.issuer_of(tenant, args).await?;
                let name = arg_str(args, "name")?;
                let change = self
                    .repo
                    .delete_binding(tenant, issuer.id, name, user_sub)
                    .await
                    .map_err(store_failed)?
                    .ok_or_else(|| format!("The binding {name:?} was already deleted."))?;
                json!({ "deleted": true, "before": change.before })
            }
            RegistryChangeKind::PublishBindingPut => {
                let spec = self.parse_publish_binding(tenant, args).await?;
                let change = self
                    .publish_repo()?
                    .put(tenant, &spec, user_sub)
                    .await
                    .map_err(store_failed)?;
                json!({ "before": change.before, "after": change.after })
            }
            RegistryChangeKind::PublishBindingDelete => {
                let name = arg_str(args, "name")?;
                let change = self
                    .publish_repo()?
                    .delete(tenant, name, user_sub)
                    .await
                    .map_err(store_failed)?
                    .ok_or_else(|| format!("The publish binding {name:?} was already deleted."))?;
                json!({ "deleted": true, "before": change.before })
            }
            RegistryChangeKind::EnvironmentPut => {
                let spec = self.parse_environment(tenant, args).await?;
                let change = self
                    .environment_repo()?
                    .put(tenant, &spec, user_sub)
                    .await
                    .map_err(store_failed)?;
                json!({ "before": change.before, "after": change.after })
            }
            RegistryChangeKind::EnvironmentDelete => {
                let name = arg_str(args, "name")?;
                let change = self
                    .environment_repo()?
                    .delete(tenant, name, user_sub)
                    .await
                    .map_err(store_failed)?
                    .ok_or_else(|| format!("The environment {name:?} was already deleted."))?;
                json!({ "deleted": true, "before": change.before })
            }
        };
        Ok(answer)
    }

    /// The tenant's publish bindings (AEGIS ADR-174 D6, Update of
    /// 2026-12-22).
    pub async fn publish_bindings(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<PublishBindingRecord>, String> {
        self.publish_repo()?
            .list(tenant)
            .await
            .map_err(store_failed)
    }

    /// The tenant's deploy environments, each with `deployments`, the runs
    /// that last entered it (Carbon Forge ADR-0217 D3.9).
    pub async fn environments(&self, tenant: &TenantId) -> Result<Vec<Value>, String> {
        let repo = self.environment_repo()?;
        let mut listed = Vec::new();
        for environment in repo.list(tenant).await.map_err(store_failed)? {
            let deployments = repo
                .history(tenant, &environment.spec.name, LISTED_DEPLOYMENTS)
                .await
                .map_err(store_failed)?;
            let mut view = json!(environment);
            view["deployments"] = json!(deployments);
            listed.push(view);
        }
        Ok(listed)
    }

    /// The tenant's issuers.
    pub async fn issuers(&self, tenant: &TenantId) -> Result<Vec<Issuer>, String> {
        self.repo.list_issuers(tenant).await.map_err(store_failed)
    }

    /// The tenant's bindings.
    pub async fn bindings(&self, tenant: &TenantId) -> Result<Vec<Binding>, String> {
        self.repo.list_bindings(tenant).await.map_err(store_failed)
    }
}

#[cfg(test)]
#[path = "workload_identity_service_tests.rs"]
mod tests;
