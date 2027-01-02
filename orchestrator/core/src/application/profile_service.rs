// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Profile service (AEGIS ADR-140 D1 to D5)
//!
//! Creates, reads, changes and deletes a person's profiles, and answers the
//! tools a set of the person's bindings may be narrowed to.
//!
//! **What is checked at create and update.** The name (D1's bounds, unique
//! for the owner ignoring case); each binding newly listed is the owner's
//! own and active (a binding the stored profile already holds may since
//! have been removed, D4, and stays); each tool pattern parses and admits
//! something the owner's security context admits for the families of the
//! profile's active bindings, else D2's sentence; the repository default is
//! one of the owner's repositories in the tenant; the instructions and the
//! notes workspace are within bounds.
//!
//! **A binding's families** (the grant's reading of `credential_service.rs`
//! [`is_mailbox_binding`] and [`is_calendar_binding`]): a mailbox governs
//! `mail.*`, a calendar account `calendar.*` (one OAuth binding with both
//! settings governs both), and every binding governs `<provider>.*`, which
//! is a remote server's family when the provider names one.
//!
//! **Available tools** (the grant's reading R1): for a family the builtin
//! catalogue has tools of (`mail`, `calendar`), each of those tools the
//! security context admits, `gated` from the router's approval marks; for
//! any other family (a remote server's), each of the node configuration's
//! `tool_capabilities` names in it that the security context admits, gated
//! the same way, and one `<family>.*` entry, `gated: false`, when the
//! security context admits some tool of it.
//!
//! **A run on a profile** (D6, D7, D9; the trait [`RunProfiles`]): at a
//! start the profile is read as its owner's and its active bindings become
//! the run's `contexts` (mailboxes under `imap`, calendar accounts under
//! `caldav`, every other binding under its provider); at each call of a
//! governed tool its allow-list is read again. Deleting a profile revokes
//! its standing choices through [`ProfileStandingChoices`].

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::application::credential_service::{
    is_calendar_binding, is_mailbox_binding, CredentialActor, CredentialManagementService,
};
use crate::domain::credential::{CredentialBindingId, CredentialStatus, UserCredentialBinding};
use crate::domain::git_repo::{GitRepoBindingId, GitRepoBindingRepository};
use crate::domain::iam::UserIdentity;
use crate::domain::node_config::ToolCapabilityConfig;
use crate::domain::profile::{
    binding_refusal, check_instructions, check_name, check_notes_workspace, narrow_refusal,
    Profile, ProfileId, ProfileRepository, ProfileSave, ToolAllowList, ToolPattern,
    BINDINGS_DUPLICATE_REFUSAL, BINDINGS_SHAPE_REFUSAL, NAME_TAKEN_REFUSAL, REPOSITORY_REFUSAL,
    TOOLS_SHAPE_REFUSAL,
};
use crate::domain::repository::RepositoryError;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::SecurityContext;
use crate::domain::tenant::TenantId;
use crate::infrastructure::tool_router::ToolRouter;

/// The family of the mail tools.
pub const MAIL_FAMILY: &str = "mail";
/// The family of the calendar tools.
pub const CALENDAR_FAMILY: &str = "calendar";

/// Why a profile call was not done.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProfileError {
    /// Refused before anything was stored: the sentence.
    #[error("{0}")]
    Refused(String),
    /// No such profile, or not the caller's.
    #[error("Not found")]
    NotFound,
    #[error("Profile store failed: {0}")]
    Repository(String),
}

impl From<RepositoryError> for ProfileError {
    fn from(e: RepositoryError) -> Self {
        Self::Repository(e.to_string())
    }
}

/// The owner's credential bindings in the tenant, active or not. One of
/// another tenant is not usable in it (Zaru ADR-0085 S5).
#[async_trait]
pub trait ProfileBindingSource: Send + Sync {
    async fn owner_bindings(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>>;

    /// `user_sub`'s binding `id`, whichever tenant it is in now, to say
    /// what a profile of `tenant_id` names, never to use it. `None` for one
    /// that is gone. The default reads [`Self::owner_bindings`].
    async fn named_binding(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let held = self.owner_bindings(tenant_id, user_sub).await?;
        Ok(held.into_iter().find(|b| &b.id == id))
    }
}

#[async_trait]
impl ProfileBindingSource for Arc<dyn CredentialManagementService> {
    async fn owner_bindings(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let mut bindings = self.list_bindings(tenant_id, user_sub).await?;
        // A plan or an apply names an App's connection itself; no profile does.
        bindings.retain(is_chosen_by_profiles);
        Ok(bindings)
    }

    async fn named_binding(
        &self,
        _tenant_id: &TenantId,
        user_sub: &str,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        // Read by the platform, as the binding may be in another tenant;
        // only its owner's is answered, and none that no profile names.
        let reader = CredentialActor::Operator { may_write: false };
        Ok(self
            .get_binding(&reader, id)
            .await?
            .filter(|b| b.owner_user_id == user_sub && is_chosen_by_profiles(b)))
    }
}

/// Whether a profile may name `binding`: any but one that holds an App's key.
fn is_chosen_by_profiles(binding: &UserCredentialBinding) -> bool {
    binding.credential_type != crate::domain::credential::CredentialType::App
}

/// What a run's dispatch reads of its profile at a call (AEGIS ADR-140 D2,
/// D7): the allow-list as it stands now, and the families it governs: those
/// of every binding the profile names, usable or not, and those its list
/// names. While a binding it names is gone, whose families are not known, it
/// governs every family of connections, so none is opened by the deletion.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileAdmission {
    pub tools: ToolAllowList,
    pub families: Vec<String>,
}

impl ProfileAdmission {
    /// Whether the profile governs `tool_name`: its family (the name before
    /// the first dot) is one of the profile's bindings' families (D2), or
    /// `aegis`, which every profile governs (P1).
    pub fn governs(&self, tool_name: &str) -> bool {
        let family = tool_name.split('.').next().unwrap_or(tool_name);
        tool_name.contains('.')
            && (family == crate::domain::aegis_presets::AEGIS_FAMILY
                || self.families.iter().any(|f| f == family))
    }

    /// Whether the profile lets `tool_name` through to the security
    /// context's and the gate's own checks: a tool it does not govern
    /// always, a governed one when its list admits it (D2, D7).
    pub fn admits(&self, tool_name: &str) -> bool {
        !self.governs(tool_name) || self.tools.admits(tool_name)
    }
}

/// A profile as one call reads it: its connections and its admission,
/// from one read of the profile and of its owner's bindings.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileResolution {
    pub contexts: Map<String, Value>,
    pub admission: ProfileAdmission,
}

/// A run's profile, as a start and a call read it (AEGIS ADR-140 D6, D7).
/// `ProfileError::NotFound` answers a profile that is not `person`'s in
/// `tenant`, or that was deleted; the caller refuses with
/// [`PROFILE_GONE`](crate::domain::execution::PROFILE_GONE).
#[async_trait]
pub trait RunProfiles: Send + Sync {
    /// D6: the profile's active bindings as the run's per-server
    /// `contexts` map, read at its start.
    async fn contexts_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<Map<String, Value>, ProfileError>;

    /// D7: the profile's allow-list and governed families, read at a call.
    async fn admission_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<ProfileAdmission, ProfileError>;

    /// The owner of the workspace's profile `id`, whoever reads it: the
    /// person a workload's binding's profile is read as (AEGIS ADR-164 W6),
    /// as its owner's key would read it. `None` when there is no such
    /// profile in `tenant`, or it cannot be read.
    async fn owner_of(&self, _tenant: &TenantId, _id: Uuid) -> Option<String> {
        None
    }

    /// The labels of the active connections the profile names that are in
    /// another workspace than `tenant`, and so not usable on it (Zaru
    /// ADR-0085 S5): a run on it is refused at its start (S7).
    async fn elsewhere_of(
        &self,
        _tenant: &TenantId,
        _person: Option<&str>,
        _id: Uuid,
    ) -> Result<Vec<String>, ProfileError> {
        Ok(Vec::new())
    }

    /// The ids of the connections the profile names that were deleted or
    /// revoked since (AEGIS ADR-140 D4): a run on it starts without them,
    /// and its start says so (Zaru ADR-0085 S10).
    async fn gone_of(
        &self,
        _tenant: &TenantId,
        _person: Option<&str>,
        _id: Uuid,
    ) -> Result<Vec<String>, ProfileError> {
        Ok(Vec::new())
    }

    /// The profile's name, for a refusal that names it; `None` when it
    /// cannot be read.
    async fn name_of(
        &self,
        _tenant: &TenantId,
        _person: Option<&str>,
        _id: Uuid,
    ) -> Option<String> {
        None
    }

    /// The profile's connections and admission together, for a call that
    /// needs both: [`Self::contexts_of`] and [`Self::admission_of`] unless
    /// a store reads them in one.
    async fn resolution_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<ProfileResolution, ProfileError> {
        Ok(ProfileResolution {
            contexts: self.contexts_of(tenant, person, id).await?,
            admission: self.admission_of(tenant, person, id).await?,
        })
    }
}

/// Where deleting a profile revokes the standing choices made in it
/// (AEGIS ADR-140 D9): the approval gate's service.
#[async_trait]
pub trait ProfileStandingChoices: Send + Sync {
    async fn revoke_profile_choices(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        profile_id: Uuid,
    ) -> anyhow::Result<u64>;
}

#[async_trait]
impl ProfileStandingChoices for crate::application::tool_approval_service::ToolApprovalService {
    async fn revoke_profile_choices(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        profile_id: Uuid,
    ) -> anyhow::Result<u64> {
        self.revoke_profile_policies(tenant, user_sub, profile_id)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// The `contexts` keys a binding is chosen under at a run's start (D6): a
/// mailbox under `imap` and a calendar account under `caldav` (one OAuth
/// binding with both settings under both), every other binding under its
/// provider.
pub fn context_keys(binding: &UserCredentialBinding) -> Vec<String> {
    let mut keys = Vec::new();
    if is_mailbox_binding(binding) {
        keys.push(crate::application::tools::builtin_mail::MailActing::choice_key().to_string());
    }
    if is_calendar_binding(binding) {
        keys.push(
            crate::application::tools::builtin_calendar::CalendarActing::choice_key().to_string(),
        );
    }
    if keys.is_empty() {
        keys.push(binding.provider.as_str().to_string());
    }
    keys
}

/// What the profile pages are offered: the builtin tools, the node
/// configuration's named tool capabilities, and which tools are gated.
pub trait ProfileToolCatalogue: Send + Sync {
    /// Every builtin tool, by name and description.
    fn builtin_tools(&self) -> Vec<(String, String)>;
    /// The exact tool names the node configuration's `tool_capabilities`
    /// speaks for (its wildcard entries are left out).
    fn capability_names(&self) -> Vec<String>;
    /// Whether a call of the tool waits at the approval gate.
    fn requires_approval(&self, tool_name: &str) -> bool;
}

/// The catalogue of a running node: the tool router and its configuration.
pub struct RouterToolCatalogue {
    router: Arc<ToolRouter>,
    capability_names: Vec<String>,
}

impl RouterToolCatalogue {
    pub fn new(router: Arc<ToolRouter>, tool_capabilities: &[ToolCapabilityConfig]) -> Self {
        Self {
            router,
            capability_names: tool_capabilities
                .iter()
                .map(|entry| entry.tool_pattern.clone())
                .filter(|pattern| !pattern.contains('*'))
                .collect(),
        }
    }
}

impl ProfileToolCatalogue for RouterToolCatalogue {
    fn builtin_tools(&self) -> Vec<(String, String)> {
        ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|d| (d.name, d.description))
            .collect()
    }

    fn capability_names(&self) -> Vec<String> {
        self.capability_names.clone()
    }

    fn requires_approval(&self, tool_name: &str) -> bool {
        self.router.requires_approval(tool_name)
    }
}

/// Sets a field to the value given, absent and `null` told apart: an
/// absent field stays `None`, a given one (`null` included) is `Some`.
fn given<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// What a person sends to make a profile (D3).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProfileDraft {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bindings: Value,
    #[serde(default)]
    pub tools: Value,
    #[serde(default)]
    pub repository: Option<Value>,
    #[serde(default)]
    pub notes_workspace: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    /// Saves a profile whose `tools` is empty, which allows nothing;
    /// without it an empty list is refused.
    #[serde(default)]
    pub confirm_none: bool,
}

/// What a person sends to change a profile (D3): any field; `bindings` and
/// `tools` are replaced whole; `null` clears a default.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProfilePatch {
    #[serde(default, deserialize_with = "given")]
    pub name: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    pub bindings: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    pub tools: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    pub repository: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    pub notes_workspace: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    pub instructions: Option<Value>,
    /// Where a change of `tools` came from, for the audit: the
    /// conversation and the refused tool whose grant card the person
    /// answered. Never changes the profile.
    #[serde(default)]
    pub source: Option<crate::domain::profile::ProfileChangeSource>,
    /// Keeps a profile whose `tools` is left empty, which allows nothing;
    /// without it a change leaving the list empty is refused.
    #[serde(default)]
    pub confirm_none: bool,
}

/// One of a profile's bindings as a read answers it (D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileBindingView {
    pub binding_id: CredentialBindingId,
    /// `active`; `removed` for a binding revoked or deleted since; or the
    /// binding's own status (`expired`, `pending_oauth`, `pending_migration`)
    /// otherwise.
    pub state: &'static str,
    /// The binding's label, when it still exists.
    pub label: Option<String>,
}

/// A profile with its bindings' states.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileView {
    pub profile: Profile,
    pub bindings: Vec<ProfileBindingView>,
}

/// One tool a profile may be narrowed to (D3's `available-tools`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableTool {
    pub name: String,
    pub description: String,
    pub family: String,
    pub gated: bool,
    /// Why an own server's tools could not be listed: its `<family>.*`
    /// entry is then the only one offered for it.
    pub unlisted: Option<String>,
    /// The `aegis` preset holding the tool
    /// ([`crate::domain::aegis_presets`]); `None` for any other tool.
    pub preset: Option<&'static str>,
    /// An `aegis` tool the owner's tier context does not admit and the
    /// context their runs execute in does: a profile may hold it, and only
    /// a run uses it.
    pub runs_only: bool,
    /// A live preset's entry (`@aegis:plumbing`): its members now. `None`
    /// for every other entry.
    pub members: Option<Vec<String>>,
}

/// The families a binding's tools belong to (the grant's reading).
pub fn binding_families(binding: &UserCredentialBinding) -> Vec<String> {
    let mut families = Vec::new();
    if is_mailbox_binding(binding) {
        families.push(MAIL_FAMILY.to_string());
    }
    if is_calendar_binding(binding) {
        families.push(CALENDAR_FAMILY.to_string());
    }
    let provider = binding.provider.as_str().to_string();
    if !families.contains(&provider) {
        families.push(provider);
    }
    families
}

/// The state of a binding revoked or deleted since (D4).
const REMOVED: &str = "removed";

fn binding_state(binding: Option<&UserCredentialBinding>) -> &'static str {
    match binding.map(|b| &b.status) {
        Some(CredentialStatus::Active) => "active",
        None | Some(CredentialStatus::Revoked) => REMOVED,
        Some(CredentialStatus::Expired) => "expired",
        Some(CredentialStatus::PendingOAuth) => "pending_oauth",
        Some(CredentialStatus::PendingMigration) => "pending_migration",
    }
}

/// A person's own MCP servers as a profile reads them (AEGIS ADR-137 R9,
/// ADR-158 Update of 2026-12-11): which of a person's bindings is an own
/// server their security context admits, and its tools, so a profile can
/// offer and keep them one by one.
#[async_trait]
pub trait ProfileOwnServers: Send + Sync {
    /// The family of `binding` when it is an own server that the security
    /// context named `context` admits (`own_servers: true`); `None` for any
    /// other binding, or a context that admits no own server.
    fn admitted_own_family(&self, context: &str, binding: &UserCredentialBinding)
        -> Option<String>;
    /// The families whose tools act through a person's connection: the mail
    /// and calendar tools', and each remote server's the platform registers.
    fn connection_families(&self) -> Vec<String> {
        vec![MAIL_FAMILY.to_string(), CALENDAR_FAMILY.to_string()]
    }
    /// The tools `binding`'s server lists, as the platform calls them
    /// (`<family>.<tool>`) with their descriptions: now, or its last good
    /// listing when the server cannot be listed now. `Err` is the reason no
    /// listing could be given.
    async fn own_server_tools(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        context: &SecurityContext,
        binding: &UserCredentialBinding,
    ) -> Result<Vec<(String, String)>, String>;
}

/// A person's profiles.
pub struct ProfileService {
    repo: Arc<dyn ProfileRepository>,
    bindings: Arc<dyn ProfileBindingSource>,
    security_contexts: Arc<dyn SecurityContextRepository>,
    catalogue: Arc<dyn ProfileToolCatalogue>,
    repositories: Option<Arc<dyn GitRepoBindingRepository>>,
    /// Where a deleted profile's standing choices are revoked (D9); wired
    /// once at startup, after the approval gate exists.
    standing_choices: OnceLock<Arc<dyn ProfileStandingChoices>>,
    /// The person's own servers (ADR-158 Update of 2026-12-11); wired once
    /// at startup, after the tool invocation service exists. Unset, no
    /// binding is read as an own server.
    own_servers: OnceLock<Arc<dyn ProfileOwnServers>>,
}

impl ProfileService {
    pub fn new(
        repo: Arc<dyn ProfileRepository>,
        bindings: Arc<dyn ProfileBindingSource>,
        security_contexts: Arc<dyn SecurityContextRepository>,
        catalogue: Arc<dyn ProfileToolCatalogue>,
        repositories: Option<Arc<dyn GitRepoBindingRepository>>,
    ) -> Self {
        Self {
            repo,
            bindings,
            security_contexts,
            catalogue,
            repositories,
            standing_choices: OnceLock::new(),
            own_servers: OnceLock::new(),
        }
    }

    /// Revoke a deleted profile's standing choices through `choices`
    /// (AEGIS ADR-140 D9). Wired once at startup.
    pub fn set_standing_choices(&self, choices: Arc<dyn ProfileStandingChoices>) {
        // OnceLock silently ignores a second set; wired once at startup.
        let _ = self.standing_choices.set(choices);
    }

    /// Read own servers through `own_servers` (ADR-158 Update of
    /// 2026-12-11). Wired once at startup.
    pub fn set_own_servers(&self, own_servers: Arc<dyn ProfileOwnServers>) {
        let _ = self.own_servers.set(own_servers);
    }

    /// The own servers among the profile's active bindings that `context`
    /// admits, each with its family, in order.
    fn admitted_own_servers<'a>(
        &self,
        context: &SecurityContext,
        bindings: &[CredentialBindingId],
        owned: &'a [UserCredentialBinding],
    ) -> Vec<(String, &'a UserCredentialBinding)> {
        let Some(own) = self.own_servers.get() else {
            return Vec::new();
        };
        bindings
            .iter()
            .filter_map(|id| {
                owned
                    .iter()
                    .find(|b| &b.id == id && b.status == CredentialStatus::Active)
            })
            .filter_map(|b| {
                own.admitted_own_family(&context.name, b)
                    .map(|family| (family, b))
            })
            .collect()
    }

    /// `context` as a call is evaluated against it (ADR-137 R9): with
    /// `<family>.*` for each own server among the bindings it admits, so a
    /// pattern naming an own server's tool is checked as the dispatch
    /// checks the call.
    fn admitting_own_servers(
        &self,
        context: Option<SecurityContext>,
        bindings: &[CredentialBindingId],
        owned: &[UserCredentialBinding],
    ) -> Option<SecurityContext> {
        let mut context = context?;
        let families: Vec<String> = self
            .admitted_own_servers(&context, bindings, owned)
            .into_iter()
            .map(|(family, _)| family)
            .collect();
        for family in families {
            let pattern = format!("{family}.*");
            if !context
                .capabilities
                .iter()
                .any(|c| c.tool_pattern == pattern)
            {
                context
                    .capabilities
                    .push(crate::domain::security_context::Capability {
                        tool_pattern: pattern,
                        path_allowlist: None,
                        command_allowlist: None,
                        subcommand_allowlist: None,
                        domain_allowlist: None,
                        max_response_size: None,
                        rate_limit: None,
                        max_concurrent: None,
                        env_var_denylist: None,
                    });
            }
        }
        Some(context)
    }

    /// The person's own profile, not deleted (D6); `NotFound` otherwise.
    async fn of_person(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<Profile, ProfileError> {
        let person = person
            .filter(|p| !p.is_empty())
            .ok_or(ProfileError::NotFound)?;
        match self.repo.find(&ProfileId(id)).await? {
            Some(p) if p.user_sub == person && &p.tenant_id == tenant && p.deleted_at.is_none() => {
                Ok(p)
            }
            _ => Err(ProfileError::NotFound),
        }
    }

    async fn owner_bindings(
        &self,
        tenant: &TenantId,
        sub: &str,
    ) -> Result<Vec<UserCredentialBinding>, ProfileError> {
        let bindings = self
            .bindings
            .owner_bindings(tenant, sub)
            .await
            .map_err(|e| ProfileError::Repository(format!("binding lookup failed: {e}")))?;
        Ok(bindings
            .into_iter()
            .filter(|b| b.owner_user_id == sub && &b.tenant_id == tenant)
            .collect())
    }

    /// The owner's security context; one the node does not know admits
    /// nothing.
    async fn security_context(
        &self,
        owner: &UserIdentity,
    ) -> Result<Option<SecurityContext>, ProfileError> {
        let name = owner.to_security_context_name();
        let found = self
            .security_contexts
            .find_by_name(&name)
            .await
            .map_err(|e| {
                ProfileError::Repository(format!("security context lookup failed: {e}"))
            })?;
        if found.is_none() {
            tracing::warn!(security_context = %name, "a profile owner's security context is unknown to this node");
        }
        Ok(found)
    }

    fn view(profile: Profile, owned: &[UserCredentialBinding]) -> ProfileView {
        let bindings = profile
            .bindings
            .iter()
            .map(|id| {
                let binding = owned.iter().find(|b| &b.id == id);
                ProfileBindingView {
                    binding_id: *id,
                    state: binding_state(binding),
                    label: binding.map(|b| b.metadata.label.clone()),
                }
            })
            .collect();
        ProfileView { profile, bindings }
    }

    /// Parse a `bindings` value into ids, each listed once.
    fn parse_bindings(raw: &Value) -> Result<Vec<CredentialBindingId>, ProfileError> {
        let refuse = || ProfileError::Refused(BINDINGS_SHAPE_REFUSAL.to_string());
        let items = match raw {
            Value::Null => return Ok(Vec::new()),
            Value::Array(items) => items,
            _ => return Err(refuse()),
        };
        let mut ids = Vec::with_capacity(items.len());
        for item in items {
            let raw = item.as_str().ok_or_else(refuse)?;
            let id = Uuid::parse_str(raw)
                .map(CredentialBindingId)
                .map_err(|_| ProfileError::Refused(binding_refusal(raw)))?;
            if ids.contains(&id) {
                return Err(ProfileError::Refused(
                    BINDINGS_DUPLICATE_REFUSAL.to_string(),
                ));
            }
            ids.push(id);
        }
        Ok(ids)
    }

    fn parse_tools(raw: &Value) -> Result<ToolAllowList, ProfileError> {
        let items = match raw {
            Value::Null => return Ok(ToolAllowList::default()),
            Value::Array(items) => items,
            _ => return Err(ProfileError::Refused(TOOLS_SHAPE_REFUSAL.to_string())),
        };
        let mut patterns: Vec<ToolPattern> = Vec::with_capacity(items.len());
        for item in items {
            let raw = item
                .as_str()
                .ok_or_else(|| ProfileError::Refused(TOOLS_SHAPE_REFUSAL.to_string()))?;
            // P1: no profile allows every tool, and the aegis tools are
            // granted by name only.
            if raw.trim() == "*" {
                return Err(ProfileError::Refused(
                    crate::domain::profile::EVERY_TOOL_REFUSAL.to_string(),
                ));
            }
            let pattern = ToolPattern::parse(raw.trim()).map_err(ProfileError::Refused)?;
            if matches!(pattern, ToolPattern::Family(_))
                && pattern.family() == crate::domain::aegis_presets::AEGIS_FAMILY
            {
                return Err(ProfileError::Refused(
                    crate::domain::profile::aegis_family_refusal(&pattern.as_string()),
                ));
            }
            if !patterns.contains(&pattern) {
                patterns.push(pattern);
            }
        }
        Ok(ToolAllowList(patterns))
    }

    fn parse_repository(raw: Option<&Value>) -> Result<Option<Uuid>, ProfileError> {
        match raw {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(id)) => Uuid::parse_str(id)
                .map(Some)
                .map_err(|_| ProfileError::Refused(REPOSITORY_REFUSAL.to_string())),
            Some(_) => Err(ProfileError::Refused(REPOSITORY_REFUSAL.to_string())),
        }
    }

    /// D1: each binding in `newly_listed` is the owner's own active one.
    fn check_bindings(
        newly_listed: &[CredentialBindingId],
        owned: &[UserCredentialBinding],
    ) -> Result<(), ProfileError> {
        for id in newly_listed {
            let active = owned
                .iter()
                .any(|b| &b.id == id && b.status == CredentialStatus::Active);
            if !active {
                return Err(ProfileError::Refused(binding_refusal(&id.0.to_string())));
            }
        }
        Ok(())
    }

    /// The families of the profile's active bindings, in order.
    fn active_families(
        bindings: &[CredentialBindingId],
        owned: &[UserCredentialBinding],
    ) -> Vec<String> {
        let mut families: Vec<String> = Vec::new();
        for id in bindings {
            if let Some(binding) = owned
                .iter()
                .find(|b| &b.id == id && b.status == CredentialStatus::Active)
            {
                for family in binding_families(binding) {
                    if !families.contains(&family) {
                        families.push(family);
                    }
                }
            }
        }
        families
    }

    /// D2: each pattern admits something the security context admits for
    /// the families, else D2's sentence naming it. An `aegis` tool (named
    /// exactly) is admitted when the owner's context admits it, or the
    /// context the owner's runs execute in (`runs`) does (P1).
    fn check_tools(
        tools: &ToolAllowList,
        families: &[String],
        context: Option<&SecurityContext>,
        runs: Option<&SecurityContext>,
    ) -> Result<(), ProfileError> {
        for pattern in &tools.0 {
            let admitted = if pattern.family() == crate::domain::aegis_presets::AEGIS_FAMILY {
                match pattern {
                    ToolPattern::Exact(name) => {
                        context.is_some_and(|ctx| ctx.permits_tool_name(name))
                            || runs.is_some_and(|ctx| ctx.permits_tool_name(name))
                    }
                    ToolPattern::Family(_) => false,
                    ToolPattern::LivePlumbing => crate::domain::aegis_presets::platform_members()
                        .iter()
                        .all(|name| {
                            context.is_some_and(|ctx| ctx.permits_tool_name(name))
                                || runs.is_some_and(|ctx| ctx.permits_tool_name(name))
                        }),
                    ToolPattern::CarbonPipelines => {
                        crate::domain::aegis_presets::CARBON_PIPELINE_TOOLS
                            .iter()
                            .all(|name| {
                                context.is_some_and(|ctx| ctx.permits_tool_name(name))
                                    || runs.is_some_and(|ctx| ctx.permits_tool_name(name))
                            })
                    }
                }
            } else {
                families.iter().any(|f| f == pattern.family())
                    && context.is_some_and(|ctx| match pattern {
                        ToolPattern::Exact(name) => ctx.permits_tool_name(name),
                        ToolPattern::Family(family) => ctx.admits_some_tool_of(family),
                        ToolPattern::LivePlumbing | ToolPattern::CarbonPipelines => false,
                    })
            };
            if !admitted {
                return Err(ProfileError::Refused(narrow_refusal(&pattern.as_string())));
            }
        }
        Ok(())
    }

    /// The context the owner's runs execute in (P1): an `aegis` tool it
    /// admits may be held by a profile, and only a run uses it.
    async fn runs_context(&self) -> Result<Option<SecurityContext>, ProfileError> {
        self.security_contexts
            .find_by_name(crate::domain::schedule::SCHEDULED_RUN_SECURITY_CONTEXT)
            .await
            .map_err(|e| ProfileError::Repository(format!("security context lookup failed: {e}")))
    }

    /// Record a change of `profile`'s tools from `before` in the audit.
    async fn audit_tools_change(
        &self,
        profile: &Profile,
        actor: &str,
        before: Vec<String>,
        source: Option<crate::domain::profile::ProfileChangeSource>,
    ) -> Result<(), ProfileError> {
        let change = crate::domain::profile::ProfileToolsChange {
            profile_id: profile.id,
            tenant_id: profile.tenant_id.clone(),
            actor_sub: actor.to_string(),
            at: profile.updated_at,
            before,
            after: profile.tools.as_strings(),
            source,
        };
        self.repo.record_tools_change(&change).await?;
        tracing::info!(
            profile = %profile.id,
            actor,
            tools = ?change.after,
            "a profile's tools changed"
        );
        Ok(())
    }

    async fn check_repository(
        &self,
        tenant: &TenantId,
        repository: Option<Uuid>,
    ) -> Result<(), ProfileError> {
        let Some(id) = repository else {
            return Ok(());
        };
        let refused = || ProfileError::Refused(REPOSITORY_REFUSAL.to_string());
        let repositories = self.repositories.as_ref().ok_or_else(refused)?;
        let found = repositories
            .find_by_id(&GitRepoBindingId(id))
            .await
            .map_err(|e| ProfileError::Repository(format!("repository lookup failed: {e}")))?;
        match found {
            Some(binding) if &binding.tenant_id == tenant => Ok(()),
            _ => Err(refused()),
        }
    }

    async fn name_free(
        &self,
        tenant: &TenantId,
        sub: &str,
        name: &str,
        except: Option<ProfileId>,
    ) -> Result<(), ProfileError> {
        let taken = self
            .repo
            .list_for_owner(tenant, sub)
            .await?
            .iter()
            .any(|p| Some(p.id) != except && p.name.to_lowercase() == name.to_lowercase());
        if taken {
            return Err(ProfileError::Refused(NAME_TAKEN_REFUSAL.to_string()));
        }
        Ok(())
    }

    fn saved(outcome: ProfileSave) -> Result<(), ProfileError> {
        match outcome {
            ProfileSave::Saved => Ok(()),
            ProfileSave::NameTaken => Err(ProfileError::Refused(NAME_TAKEN_REFUSAL.to_string())),
        }
    }

    /// `POST /v1/profiles`.
    pub async fn create(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        draft: ProfileDraft,
    ) -> Result<ProfileView, ProfileError> {
        let name = check_name(&draft.name).map_err(ProfileError::Refused)?;
        let bindings = Self::parse_bindings(&draft.bindings)?;
        let tools = Self::parse_tools(&draft.tools)?;
        let repository = Self::parse_repository(draft.repository.as_ref())?;
        let notes_workspace = check_notes_workspace(draft.notes_workspace.as_deref())
            .map_err(ProfileError::Refused)?;
        let instructions =
            check_instructions(draft.instructions.as_deref()).map_err(ProfileError::Refused)?;
        let owned = self.owner_bindings(tenant, &owner.sub).await?;
        Self::check_bindings(&bindings, &owned)?;
        let context =
            self.admitting_own_servers(self.security_context(owner).await?, &bindings, &owned);
        Self::check_tools(
            &tools,
            &Self::active_families(&bindings, &owned),
            context.as_ref(),
            self.runs_context().await?.as_ref(),
        )?;
        if tools.0.is_empty() && !draft.confirm_none {
            return Err(ProfileError::Refused(
                crate::domain::profile::EMPTY_TOOLS_REFUSAL.to_string(),
            ));
        }
        self.check_repository(tenant, repository).await?;
        self.name_free(tenant, &owner.sub, &name, None).await?;
        let now = Utc::now();
        let profile = Profile {
            id: ProfileId::new(),
            tenant_id: tenant.clone(),
            user_sub: owner.sub.clone(),
            name,
            bindings,
            tools,
            repository,
            notes_workspace,
            instructions,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };
        Self::saved(self.repo.insert(&profile).await?)?;
        if !profile.tools.0.is_empty() {
            self.audit_tools_change(&profile, &owner.sub, Vec::new(), None)
                .await?;
        }
        Ok(Self::view(profile, &owned))
    }

    /// The owner's profile, or `NotFound` for one of another person.
    async fn owned(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        id: &ProfileId,
    ) -> Result<Profile, ProfileError> {
        match self.repo.find(id).await? {
            Some(p) if p.user_sub == owner.sub && &p.tenant_id == tenant => Ok(p),
            _ => Err(ProfileError::NotFound),
        }
    }

    /// `GET /v1/profiles`: the caller's, by name.
    pub async fn list(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
    ) -> Result<Vec<ProfileView>, ProfileError> {
        let profiles = self.repo.list_for_owner(tenant, &owner.sub).await?;
        let owned = self.owner_bindings(tenant, &owner.sub).await?;
        Ok(profiles
            .into_iter()
            .map(|p| Self::view(p, &owned))
            .collect())
    }

    /// `GET /v1/profiles/{id}`.
    pub async fn get(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        id: &ProfileId,
    ) -> Result<ProfileView, ProfileError> {
        let profile = self.owned(owner, tenant, id).await?;
        let owned = self.owner_bindings(tenant, &owner.sub).await?;
        Ok(Self::view(profile, &owned))
    }

    /// `PATCH /v1/profiles/{id}`.
    pub async fn update(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        id: &ProfileId,
        patch: ProfilePatch,
    ) -> Result<ProfileView, ProfileError> {
        let mut profile = self.owned(owner, tenant, id).await?;
        let before = profile.tools.as_strings();
        let owned = self.owner_bindings(tenant, &owner.sub).await?;
        if let Some(raw) = &patch.name {
            let raw = raw.as_str().unwrap_or_default();
            profile.name = check_name(raw).map_err(ProfileError::Refused)?;
        }
        let mut recheck_tools = false;
        if let Some(raw) = &patch.bindings {
            let bindings = Self::parse_bindings(raw)?;
            let newly: Vec<CredentialBindingId> = bindings
                .iter()
                .filter(|id| !profile.bindings.contains(id))
                .copied()
                .collect();
            Self::check_bindings(&newly, &owned)?;
            profile.bindings = bindings;
            recheck_tools = true;
        }
        if let Some(raw) = &patch.tools {
            profile.tools = Self::parse_tools(raw)?;
            recheck_tools = true;
        }
        if profile.tools.0.is_empty() && !patch.confirm_none {
            return Err(ProfileError::Refused(
                crate::domain::profile::EMPTY_TOOLS_REFUSAL.to_string(),
            ));
        }
        if recheck_tools {
            let context = self.admitting_own_servers(
                self.security_context(owner).await?,
                &profile.bindings,
                &owned,
            );
            Self::check_tools(
                &profile.tools,
                &Self::active_families(&profile.bindings, &owned),
                context.as_ref(),
                self.runs_context().await?.as_ref(),
            )?;
        }
        if let Some(raw) = &patch.repository {
            profile.repository = Self::parse_repository(Some(raw))?;
            self.check_repository(tenant, profile.repository).await?;
        }
        if let Some(raw) = &patch.notes_workspace {
            profile.notes_workspace = match raw {
                Value::Null => None,
                Value::String(text) => {
                    check_notes_workspace(Some(text)).map_err(ProfileError::Refused)?
                }
                _ => check_notes_workspace(Some("")).map_err(ProfileError::Refused)?,
            };
        }
        if let Some(raw) = &patch.instructions {
            profile.instructions = match raw {
                Value::Null => None,
                Value::String(text) => {
                    check_instructions(Some(text)).map_err(ProfileError::Refused)?
                }
                _ => {
                    return Err(ProfileError::Refused(
                        crate::domain::profile::INSTRUCTIONS_REFUSAL.to_string(),
                    ))
                }
            };
        }
        self.name_free(tenant, &owner.sub, &profile.name, Some(profile.id))
            .await?;
        profile.updated_at = Utc::now();
        match self.repo.update(&profile).await {
            Ok(outcome) => Self::saved(outcome)?,
            Err(RepositoryError::NotFound(_)) => return Err(ProfileError::NotFound),
            Err(e) => return Err(e.into()),
        }
        if profile.tools.as_strings() != before {
            self.audit_tools_change(&profile, &owner.sub, before, patch.source.clone())
                .await?;
        }
        Ok(Self::view(profile, &owned))
    }

    /// `DELETE /v1/profiles/{id}`.
    pub async fn delete(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        id: &ProfileId,
    ) -> Result<(), ProfileError> {
        let profile = self.owned(owner, tenant, id).await?;
        // D9: the profile's standing choices are revoked first, so a
        // failure leaves the profile and its choices as they were.
        if let Some(choices) = self.standing_choices.get() {
            choices
                .revoke_profile_choices(tenant, &owner.sub, profile.id.0)
                .await
                .map_err(|e| {
                    ProfileError::Repository(format!("revoking the profile's choices failed: {e}"))
                })?;
        }
        if self.repo.delete(&profile.id, Utc::now()).await? {
            Ok(())
        } else {
            Err(ProfileError::NotFound)
        }
    }

    /// `POST /v1/profiles/available-tools`: the tools the caller's security
    /// context admits for the families of `bindings` (the grant's R1).
    pub async fn available_tools(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        bindings: &Value,
    ) -> Result<Vec<AvailableTool>, ProfileError> {
        let bindings = Self::parse_bindings(bindings)?;
        let owned = self.owner_bindings(tenant, &owner.sub).await?;
        Self::check_bindings(&bindings, &owned)?;
        let Some(context) = self.security_context(owner).await? else {
            return Ok(Vec::new());
        };
        let builtin = self.catalogue.builtin_tools();
        let capability_names = self.catalogue.capability_names();
        let mut answered: Vec<AvailableTool> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let in_family =
            |name: &str, family: &str| ToolPattern::Family(family.to_string()).matches(name);
        // ADR-158 Update of 2026-12-11: an own server the context admits
        // offers each tool it lists, then `<family>.*`, which also admits
        // the tools it lists later. One that cannot be listed offers only
        // `<family>.*`, with the reason.
        let own_servers = self.admitted_own_servers(&context, &bindings, &owned);
        for family in Self::active_families(&bindings, &owned) {
            // The aegis family is offered below, whatever the bindings.
            if family == crate::domain::aegis_presets::AEGIS_FAMILY {
                continue;
            }
            if let Some((_, binding)) = own_servers.iter().find(|(f, _)| f == &family) {
                let own = self.own_servers.get().expect("an own server was admitted");
                let every = AvailableTool {
                    name: format!("{family}.*"),
                    description: format!(
                        "Every tool of {}, including tools it lists later.",
                        binding.metadata.label
                    ),
                    family: family.clone(),
                    gated: false,
                    unlisted: None,
                    preset: None,
                    runs_only: false,
                    members: None,
                };
                match own
                    .own_server_tools(tenant, &owner.sub, &context, binding)
                    .await
                {
                    Ok(tools) => {
                        for (name, description) in tools {
                            if in_family(&name, &family) && seen.insert(name.clone()) {
                                answered.push(AvailableTool {
                                    gated: self.catalogue.requires_approval(&name),
                                    name,
                                    description,
                                    family: family.clone(),
                                    unlisted: None,
                                    preset: None,
                                    runs_only: false,
                                    members: None,
                                });
                            }
                        }
                        if seen.insert(every.name.clone()) {
                            answered.push(every);
                        }
                    }
                    Err(reason) => {
                        if seen.insert(every.name.clone()) {
                            answered.push(AvailableTool {
                                unlisted: Some(reason),
                                ..every
                            });
                        }
                    }
                }
                continue;
            }
            let builtin_of: Vec<&(String, String)> = builtin
                .iter()
                .filter(|(name, _)| in_family(name, &family))
                .collect();
            if !builtin_of.is_empty() {
                for (name, description) in builtin_of {
                    if context.permits_tool_name(name) && seen.insert(name.clone()) {
                        answered.push(AvailableTool {
                            name: name.clone(),
                            description: description.clone(),
                            family: family.clone(),
                            gated: self.catalogue.requires_approval(name),
                            unlisted: None,
                            preset: None,
                            runs_only: false,
                            members: None,
                        });
                    }
                }
                continue;
            }
            for name in capability_names.iter().filter(|n| in_family(n, &family)) {
                if context.permits_tool_name(name) && seen.insert(name.clone()) {
                    answered.push(AvailableTool {
                        name: name.clone(),
                        description: String::new(),
                        family: family.clone(),
                        gated: self.catalogue.requires_approval(name),
                        unlisted: None,
                        preset: None,
                        runs_only: false,
                        members: None,
                    });
                }
            }
            let every = format!("{family}.*");
            if context.admits_some_tool_of(&family) && seen.insert(every.clone()) {
                answered.push(AvailableTool {
                    name: every,
                    description: format!("Every tool of {family} your plan allows."),
                    family: family.clone(),
                    gated: false,
                    unlisted: None,
                    preset: None,
                    runs_only: false,
                    members: None,
                });
            }
        }
        // P1: every built-in aegis tool the owner's context admits, and
        // `runs_only` each one only the context of the owner's runs admits;
        // never `aegis.*`.
        let runs = self.runs_context().await?;
        for (name, description) in builtin
            .iter()
            .filter(|(name, _)| crate::domain::aegis_presets::is_aegis_tool(name))
        {
            let runs_only = if context.permits_tool_name(name) {
                false
            } else if runs.as_ref().is_some_and(|ctx| ctx.permits_tool_name(name)) {
                true
            } else {
                continue;
            };
            if seen.insert(name.clone()) {
                answered.push(AvailableTool {
                    name: name.clone(),
                    description: description.clone(),
                    family: crate::domain::aegis_presets::AEGIS_FAMILY.to_string(),
                    gated: self.catalogue.requires_approval(name),
                    unlisted: None,
                    preset: crate::domain::aegis_presets::preset_of(name),
                    runs_only,
                    members: None,
                });
            }
        }
        // The live preset, one entry, when every member of `platform` is
        // admitted by the owner's context or their runs' (as a save checks).
        let platform = crate::domain::aegis_presets::platform_members();
        let every_member = platform.iter().all(|name| {
            context.permits_tool_name(name)
                || runs.as_ref().is_some_and(|ctx| ctx.permits_tool_name(name))
        });
        if every_member {
            answered.push(AvailableTool {
                name: crate::domain::profile::LIVE_PLUMBING.to_string(),
                description: "Every read-only platform tool, including ones added later."
                    .to_string(),
                family: crate::domain::aegis_presets::AEGIS_FAMILY.to_string(),
                gated: false,
                unlisted: None,
                preset: Some(crate::domain::aegis_presets::PLATFORM_PRESET),
                runs_only: false,
                members: Some(platform.iter().map(|name| name.to_string()).collect()),
            });
        }
        // ITEM-1268: "Use for Carbon pipelines", one entry whatever the
        // bindings, when every pipeline tool is admitted by the owner's
        // context or their runs' (as a save checks).
        let pipeline = crate::domain::aegis_presets::CARBON_PIPELINE_TOOLS;
        let every_pipeline_tool = pipeline.iter().all(|name| {
            context.permits_tool_name(name)
                || runs.as_ref().is_some_and(|ctx| ctx.permits_tool_name(name))
        });
        if every_pipeline_tool {
            answered.push(AvailableTool {
                name: crate::domain::profile::CARBON_PIPELINES.to_string(),
                description: "Use for Carbon pipelines: exactly the tools Carbon Forge's \
                              pipelines call, kept current."
                    .to_string(),
                family: crate::domain::aegis_presets::AEGIS_FAMILY.to_string(),
                gated: false,
                unlisted: None,
                preset: None,
                runs_only: false,
                members: Some(pipeline.iter().map(|name| name.to_string()).collect()),
            });
        }
        Ok(answered)
    }
}

#[async_trait]
impl RunProfiles for ProfileService {
    async fn contexts_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<Map<String, Value>, ProfileError> {
        let profile = self.of_person(tenant, person, id).await?;
        let owned = self.owner_bindings(tenant, &profile.user_sub).await?;
        Ok(Self::contexts_from(&profile, &owned))
    }

    async fn admission_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        let profile = self.of_person(tenant, person, id).await?;
        let owned = self.owner_bindings(tenant, &profile.user_sub).await?;
        let elsewhere = self.named_elsewhere(&profile, &owned).await?;
        Ok(self.admission_from(profile, &owned, &elsewhere))
    }

    async fn elsewhere_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<Vec<String>, ProfileError> {
        let profile = self.of_person(tenant, person, id).await?;
        let owned = self.owner_bindings(tenant, &profile.user_sub).await?;
        Ok(self
            .named_elsewhere(&profile, &owned)
            .await?
            .into_iter()
            .filter(|b| b.status == CredentialStatus::Active)
            .map(|b| b.metadata.label)
            .collect())
    }

    async fn gone_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<Vec<String>, ProfileError> {
        let profile = self.of_person(tenant, person, id).await?;
        let owned = self.owner_bindings(tenant, &profile.user_sub).await?;
        let elsewhere = self.named_elsewhere(&profile, &owned).await?;
        Ok(profile
            .bindings
            .iter()
            .filter(|id| {
                let named = owned.iter().chain(&elsewhere).find(|b| &b.id == *id);
                binding_state(named) == REMOVED
            })
            .map(|id| id.0.to_string())
            .collect())
    }

    /// One read of the profile and of its owner's bindings for both.
    async fn resolution_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: Uuid,
    ) -> Result<ProfileResolution, ProfileError> {
        let profile = self.of_person(tenant, person, id).await?;
        let owned = self.owner_bindings(tenant, &profile.user_sub).await?;
        let elsewhere = self.named_elsewhere(&profile, &owned).await?;
        Ok(ProfileResolution {
            contexts: Self::contexts_from(&profile, &owned),
            admission: self.admission_from(profile, &owned, &elsewhere),
        })
    }

    async fn name_of(&self, tenant: &TenantId, person: Option<&str>, id: Uuid) -> Option<String> {
        self.of_person(tenant, person, id)
            .await
            .ok()
            .map(|p| p.name)
    }

    async fn owner_of(&self, tenant: &TenantId, id: Uuid) -> Option<String> {
        match self.repo.find(&ProfileId(id)).await {
            Ok(Some(p)) if &p.tenant_id == tenant && p.deleted_at.is_none() => Some(p.user_sub),
            _ => None,
        }
    }
}

impl ProfileService {
    /// D6: the profile's active bindings as a run's per-server `contexts`.
    fn contexts_from(profile: &Profile, owned: &[UserCredentialBinding]) -> Map<String, Value> {
        let mut contexts: Map<String, Value> = Map::new();
        for binding_id in &profile.bindings {
            // D4: a removed binding stays in the profile and is not used.
            let Some(binding) = owned
                .iter()
                .find(|b| &b.id == binding_id && b.status == CredentialStatus::Active)
            else {
                continue;
            };
            for key in context_keys(binding) {
                let entry = contexts
                    .entry(key)
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Value::Array(ids) = entry {
                    ids.push(Value::String(binding_id.0.to_string()));
                }
            }
        }
        contexts
    }

    /// The bindings the profile names that are not among `owned`, its
    /// owner's in its tenant: those that are in another tenant now. One
    /// that is gone is not answered.
    async fn named_elsewhere(
        &self,
        profile: &Profile,
        owned: &[UserCredentialBinding],
    ) -> Result<Vec<UserCredentialBinding>, ProfileError> {
        let mut elsewhere = Vec::new();
        for id in &profile.bindings {
            if owned.iter().any(|b| &b.id == id) {
                continue;
            }
            let named = self
                .bindings
                .named_binding(&profile.tenant_id, &profile.user_sub, id)
                .await
                .map_err(|e| ProfileError::Repository(format!("binding lookup failed: {e}")))?;
            elsewhere.extend(named);
        }
        Ok(elsewhere)
    }

    /// The families whose tools act through a person's connection
    /// ([`ProfileOwnServers::connection_families`]); the mail and calendar
    /// tools' until the own servers are wired.
    fn connection_families(&self) -> Vec<String> {
        match self.own_servers.get() {
            Some(own) => own.connection_families(),
            None => vec![MAIL_FAMILY.to_string(), CALENDAR_FAMILY.to_string()],
        }
    }

    /// D7: the profile's allow-list and the families it governs: of every
    /// binding it names, in its tenant (`owned`) or another (`elsewhere`),
    /// active or not, and of every pattern of its list. A binding in neither
    /// is gone and its families with it, so the profile then governs every
    /// family of connections.
    fn admission_from(
        &self,
        profile: Profile,
        owned: &[UserCredentialBinding],
        elsewhere: &[UserCredentialBinding],
    ) -> ProfileAdmission {
        let mut families = Self::active_families(&profile.bindings, owned);
        let known = |id: &CredentialBindingId| owned.iter().chain(elsewhere).any(|b| &b.id == id);
        let of_gone = if profile.bindings.iter().all(known) {
            Vec::new()
        } else {
            self.connection_families()
        };
        let named = profile
            .bindings
            .iter()
            .filter_map(|id| owned.iter().chain(elsewhere).find(|b| &b.id == id))
            .flat_map(binding_families);
        let listed = profile
            .tools
            .0
            .iter()
            .map(|pattern| pattern.family().to_string())
            .filter(|family| family != crate::domain::aegis_presets::AEGIS_FAMILY);
        for family in named.chain(listed).chain(of_gone) {
            if !families.contains(&family) {
                families.push(family);
            }
        }
        ProfileAdmission {
            families,
            tools: profile.tools,
        }
    }
}

#[cfg(test)]
#[path = "profile_service_tests.rs"]
mod profile_service_tests;
